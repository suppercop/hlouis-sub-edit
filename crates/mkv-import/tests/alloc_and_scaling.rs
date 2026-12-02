//! Zero-allocation SRT->ASS tag conversion & picker selection + scaling tests for `mkv-import`.

use ass_core::AssTime;
use mkv_import::{TrackPickerModel, convert_srt_events_to_ass, srt_text_to_ass_into};
use mkv_subs::{SubtitleCodec, TrackInfo, TrackType};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::hint::black_box;
use std::time::Instant;

struct CountingAlloc;

thread_local! {
    // `const` TLS initializer guarantees zero heap allocation on first access, isolating counts
    // to the current test thread so harness / sibling threads cannot cause flaky failures.
    static THREAD_ALLOCS: Cell<usize> = const { Cell::new(0) };
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

// SAFETY: Delegates directly to the system global allocator after bumping a thread-local counter.
#[allow(unsafe_code)]
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let _ = THREAD_ALLOCS.try_with(|c| c.set(c.get().wrapping_add(1)));
        // SAFETY: Forwarding `layout` directly to `System::alloc` satisfies `GlobalAlloc`.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: Forwarding `ptr` and `layout` directly to `System::dealloc` satisfies `GlobalAlloc`.
        unsafe { System.dealloc(ptr, layout) }
    }
}

fn allocs() -> usize {
    THREAD_ALLOCS.with(Cell::get)
}

fn make_tracks(n: usize) -> Vec<TrackInfo> {
    (0..n)
        .map(|i| TrackInfo {
            number: (i as u64) + 1,
            track_type: TrackType::Subtitle,
            codec_id: "S_TEXT/UTF8".to_owned(),
            subtitle_codec: SubtitleCodec::Srt,
            language: Some("vie".to_owned()),
            language_bcp47: None,
            name: Some(format!("Sub {i}")),
            is_default: i == 0,
            is_forced: false,
            codec_private: None,
            encodings: Vec::new(),
        })
        .collect()
}

fn hot_path_srt_convert_and_picker_toggle_zero_alloc() {
    let tracks = make_tracks(64);
    let mut picker = TrackPickerModel::from_tracks(&tracks);
    let mut out = String::with_capacity(512);
    let mut sel_buf = Vec::with_capacity(64);
    let sample = "<i>Xin ch\u{00e0}o</i> &amp; <font color=\"#FFFF00\">th\u{1ebf} gi\u{1edb}i</font>\nD\u{00f2}ng 2";

    let before = allocs();
    for i in 1..=64u64 {
        srt_text_to_ass_into(sample, &mut out);
        let _ = picker.toggle_select(i);
        picker.selected_track_numbers_into(&mut sel_buf);
    }
    let after = allocs();
    assert_ne!(out.len(), 0);
    assert_eq!(
        after - before,
        0,
        "mkv-import hot path allocated {} times",
        after - before
    );
}

fn scaling_n_vs_2n_srt_conversion() {
    let sample = "<i>Hello</i> &amp; <b>world</b>\n<font color=\"#00FF80\">Subtitle line</font>";
    let ev1: Vec<(AssTime, AssTime, &str)> = (0..4_000u32)
        .map(|i| {
            let s = i * 100;
            (AssTime::from_cs(s), AssTime::from_cs(s + 90), sample)
        })
        .collect();
    let ev2: Vec<(AssTime, AssTime, &str)> = (0..8_000u32)
        .map(|i| {
            let s = i * 100;
            (AssTime::from_cs(s), AssTime::from_cs(s + 90), sample)
        })
        .collect();

    // Warm up allocator / caches.
    let c1 = black_box(convert_srt_events_to_ass(&ev1, "Default").events().count());
    let c2 = black_box(convert_srt_events_to_ass(&ev2, "Default").events().count());
    assert_eq!(c1, 4_000);
    assert_eq!(c2, 8_000);

    // CPU-independent thread-local allocation-count linearity check: doubling n must stay <= 2.25x.
    let a1_before = allocs();
    let s1 = black_box(convert_srt_events_to_ass(&ev1, "Default"));
    let a1 = allocs().wrapping_sub(a1_before);
    drop(s1);

    let a2_before = allocs();
    let s2 = black_box(convert_srt_events_to_ass(&ev2, "Default"));
    let a2 = allocs().wrapping_sub(a2_before);
    drop(s2);

    assert!(
        a1 > 0 && a2 * 4 <= a1 * 9,
        "expected linear allocation scaling: n={a1} allocs, 2n={a2} allocs"
    );

    // Interleave n and 2n over 15 rounds, keeping `drop` outside the timer so OS page unmapping
    // does not skew `2n`, and compare minima so transient OS scheduling jitter does not flake
    // while super-linear regressions are still caught.
    let mut min_d1 = u128::MAX;
    let mut min_d2 = u128::MAX;
    for _ in 0..15 {
        let t1 = Instant::now();
        let s1 = black_box(convert_srt_events_to_ass(&ev1, "Default"));
        min_d1 = min_d1.min(t1.elapsed().as_nanos().max(1));
        assert_eq!(s1.events().count(), 4_000);
        drop(s1);

        let t2 = Instant::now();
        let s2 = black_box(convert_srt_events_to_ass(&ev2, "Default"));
        min_d2 = min_d2.min(t2.elapsed().as_nanos().max(1));
        assert_eq!(s2.events().count(), 8_000);
        drop(s2);
    }

    assert!(
        min_d2 <= min_d1 * 4,
        "expected near-linear scaling: n={min_d1}ns, 2n={min_d2}ns"
    );
}

#[test]
fn zero_alloc_hot_path_and_scaling() {
    hot_path_srt_convert_and_picker_toggle_zero_alloc();
    scaling_n_vs_2n_srt_conversion();
}
