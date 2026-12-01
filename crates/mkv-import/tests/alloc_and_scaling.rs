//! Zero-allocation SRT->ASS tag conversion & picker selection + scaling tests for `mkv-import`.

use ass_core::AssTime;
use mkv_import::{TrackPickerModel, convert_srt_events_to_ass, srt_text_to_ass_into};
use mkv_subs::{SubtitleCodec, TrackInfo, TrackType};
use std::alloc::{GlobalAlloc, Layout, System};
use std::hint::black_box;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

struct CountingAlloc;

static ALLOC_COUNT: AtomicUsize = AtomicUsize::new(0);

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

// SAFETY: Delegates directly to the system global allocator after bumping an atomic counter.
#[allow(unsafe_code)]
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
        // SAFETY: Forwarding `layout` directly to `System::alloc` satisfies `GlobalAlloc`.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: Forwarding `ptr` and `layout` directly to `System::dealloc` satisfies `GlobalAlloc`.
        unsafe { System.dealloc(ptr, layout) }
    }
}

fn allocs() -> usize {
    ALLOC_COUNT.load(Ordering::Relaxed)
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
    let ev1: Vec<(AssTime, AssTime, &str)> = (0..2_000u32)
        .map(|i| {
            let s = i * 100;
            (AssTime::from_cs(s), AssTime::from_cs(s + 90), sample)
        })
        .collect();
    let ev2: Vec<(AssTime, AssTime, &str)> = (0..4_000u32)
        .map(|i| {
            let s = i * 100;
            (AssTime::from_cs(s), AssTime::from_cs(s + 90), sample)
        })
        .collect();

    // Warm up allocator / caches.
    let c1 = black_box(convert_srt_events_to_ass(&ev1, "Default").events().count());
    let c2 = black_box(convert_srt_events_to_ass(&ev2, "Default").events().count());
    assert_eq!(c1, 2_000);
    assert_eq!(c2, 4_000);

    // CPU-independent allocation-count linearity check: doubling n must stay <= 2.25x allocations.
    let a1_before = allocs();
    black_box(convert_srt_events_to_ass(&ev1, "Default"));
    let a1 = allocs().saturating_sub(a1_before);

    let a2_before = allocs();
    black_box(convert_srt_events_to_ass(&ev2, "Default"));
    let a2 = allocs().saturating_sub(a2_before);

    assert!(
        a1 > 0 && a2 * 4 <= a1 * 9,
        "expected linear allocation scaling: n={a1} allocs, 2n={a2} allocs"
    );

    // Interleave n and 2n over 11 rounds and compare minima so transient OS scheduling jitter
    // does not cause false failures while super-linear regressions are still caught.
    let mut min_d1 = u128::MAX;
    let mut min_d2 = u128::MAX;
    for _ in 0..11 {
        let t1 = Instant::now();
        let n1 = convert_srt_events_to_ass(&ev1, "Default").events().count();
        min_d1 = min_d1.min(t1.elapsed().as_nanos().max(1));
        assert_eq!(n1, 2_000);

        let t2 = Instant::now();
        let n2 = convert_srt_events_to_ass(&ev2, "Default").events().count();
        min_d2 = min_d2.min(t2.elapsed().as_nanos().max(1));
        assert_eq!(n2, 4_000);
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
