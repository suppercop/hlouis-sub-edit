use layout::{DetachedVideoState, LayoutState, MinPanelSizes, ViewMode, WorkspacePreset};

fn state_for_mode(mode: ViewMode) -> LayoutState {
    LayoutState {
        mode,
        ..Default::default()
    }
}

fn assert_rects_valid(out: &layout::ComputedLayout, max_w: f32, max_h: f32, label: &str) {
    let check_rect = |r: layout::Rect, name: &str| {
        assert!(
            r.x.is_finite() && r.y.is_finite() && r.w.is_finite() && r.h.is_finite(),
            "{label} {name}: non-finite rect {r:?}"
        );
        assert!(
            r.x >= -0.01 && r.y >= -0.01 && r.w >= 0.0 && r.h >= 0.0,
            "{label} {name}: negative rect {r:?}"
        );
        assert!(
            r.x + r.w <= max_w + 0.05 && r.y + r.h <= max_h + 0.05,
            "{label} {name}: out of bounds {r:?} vs ({max_w}, {max_h})"
        );
    };
    if let Some(v) = out.video {
        check_rect(v, "video");
    }
    if let Some(a) = out.audio {
        check_rect(a, "audio");
    }
    check_rect(out.edit_box, "edit_box");
    check_rect(out.grid, "grid");
    check_rect(out.main_h_splitter, "main_h_splitter");
    if let Some(tv) = out.top_v_splitter {
        check_rect(tv, "top_v_splitter");
    }
    if let Some(ae) = out.audio_edit_splitter {
        check_rect(ae, "audio_edit_splitter");
    }
}

#[test]
fn n10_small_windows_keep_splitters_draggable_and_fair() {
    // 1. Small window in Full mode: available height 300 < 232 + 4 + 120 (356),
    //    available width 460 < 240 + 4 + 280 (524).
    //    All 3 splitters must remain draggable (changing ratio changes splitter position)
    //    and audio must not keep full 138 while edit box & grid are crushed.
    let mut lo_state = state_for_mode(ViewMode::Full);
    lo_state.top_height_ratio = 0.0;
    lo_state.video_width_ratio = 0.0;
    lo_state.audio_height_ratio = 0.0;
    let mut hi_state = state_for_mode(ViewMode::Full);
    hi_state.top_height_ratio = 1.0;
    hi_state.video_width_ratio = 1.0;
    hi_state.audio_height_ratio = 1.0;

    let out_lo = lo_state.compute(460.0, 300.0, 1.0);
    let out_hi = hi_state.compute(460.0, 300.0, 1.0);
    assert_rects_valid(&out_lo, 460.0, 300.0, "small-full-lo");
    assert_rects_valid(&out_hi, 460.0, 300.0, "small-full-hi");

    assert!(
        out_hi.main_h_splitter.y > out_lo.main_h_splitter.y + 1.0,
        "main_h_splitter stuck in small window: lo={} hi={}",
        out_lo.main_h_splitter.y,
        out_hi.main_h_splitter.y
    );
    assert!(
        out_hi.top_v_splitter.unwrap().x > out_lo.top_v_splitter.unwrap().x + 1.0,
        "top_v_splitter stuck in small window: lo={} hi={}",
        out_lo.top_v_splitter.unwrap().x,
        out_hi.top_v_splitter.unwrap().x
    );
    assert!(
        out_hi.audio_edit_splitter.unwrap().y > out_lo.audio_edit_splitter.unwrap().y + 1.0,
        "audio_edit_splitter stuck in small window: lo={} hi={}",
        out_lo.audio_edit_splitter.unwrap().y,
        out_hi.audio_edit_splitter.unwrap().y
    );
    // Audio panel scales down fairly rather than keeping full 138 when top_h is short.
    let mid_state = state_for_mode(ViewMode::Full);
    let out_mid = mid_state.compute(460.0, 300.0, 1.0);
    let aud_h = out_mid.audio.unwrap().h;
    assert!(
        aud_h < 138.0 && out_mid.edit_box.h > 40.0 && out_mid.grid.h > 70.0,
        "fair share failed in small window: audio={aud_h}, edit={}, grid={}",
        out_mid.edit_box.h,
        out_mid.grid.h
    );

    // 2. Every view mode + detached video + preferred_video_size in small windows.
    for mode in [
        ViewMode::Full,
        ViewMode::VideoAndSubs,
        ViewMode::AudioAndSubs,
        ViewMode::SubsOnly,
    ] {
        for detached in [false, true] {
            for pref in [None, Some((180.0, 140.0))] {
                let mut a = state_for_mode(mode);
                a.detached_video = DetachedVideoState {
                    detached,
                    ..Default::default()
                };
                a.preferred_video_size = pref;
                a.top_height_ratio = 0.0;
                a.video_width_ratio = 0.0;
                a.audio_height_ratio = 0.0;

                let mut b = a;
                b.top_height_ratio = 1.0;
                b.video_width_ratio = 1.0;
                b.audio_height_ratio = 1.0;

                let ra = a.compute(400.0, 220.0, 1.0);
                let rb = b.compute(400.0, 220.0, 1.0);
                assert_rects_valid(&ra, 400.0, 220.0, "small-variant-a");
                assert_rects_valid(&rb, 400.0, 220.0, "small-variant-b");

                if pref.is_none() {
                    assert!(
                        rb.main_h_splitter.y > ra.main_h_splitter.y + 0.5,
                        "mode={mode:?} detached={detached} main_h_splitter stuck: {} vs {}",
                        ra.main_h_splitter.y,
                        rb.main_h_splitter.y
                    );
                }
                if let Some(ae_a) = ra.audio_edit_splitter {
                    assert!(
                        rb.audio_edit_splitter.unwrap().y > ae_a.y + 0.5,
                        "mode={mode:?} detached={detached} pref={pref:?} audio_edit_splitter stuck"
                    );
                }
            }
        }
    }
}

#[test]
fn n10_no_threshold_jump_and_edge_sizes_safe() {
    // Crossing threshold smoothly: default mins sum_h = 232 + 4 + 120 = 356.
    // Check h from 340 to 370 in 1px steps: top_h and audio_h must vary smoothly with no jump > 3px per 1px step.
    let state = state_for_mode(ViewMode::Full);
    let mut prev_top = state.compute(1280.0, 340.0, 1.0).main_h_splitter.y;
    let mut prev_aud = state.compute(1280.0, 340.0, 1.0).audio.unwrap().h;
    for h_i in 341..=370 {
        #[allow(clippy::cast_precision_loss)]
        let h = h_i as f32;
        let out = state.compute(1280.0, h, 1.0);
        let dt = (out.main_h_splitter.y - prev_top).abs();
        let da = (out.audio.unwrap().h - prev_aud).abs();
        assert!(
            dt <= 3.0,
            "main_h_splitter jumped by {dt} at h={h} (prev={prev_top}, cur={})",
            out.main_h_splitter.y
        );
        assert!(
            da <= 3.0,
            "audio_h jumped by {da} at h={h} (prev={prev_aud}, cur={})",
            out.audio.unwrap().h
        );
        prev_top = out.main_h_splitter.y;
        prev_aud = out.audio.unwrap().h;
    }

    // Also check horizontal threshold crossing around w = 524 (240 + 4 + 280).
    let mut prev_vid = state.compute(510.0, 800.0, 1.0).video.unwrap().w;
    for w_i in 511..=540 {
        #[allow(clippy::cast_precision_loss)]
        let w = w_i as f32;
        let out = state.compute(w, 800.0, 1.0);
        let dv = (out.video.unwrap().w - prev_vid).abs();
        assert!(
            dv <= 3.0,
            "video_w jumped by {dv} at w={w} (prev={prev_vid}, cur={})",
            out.video.unwrap().w
        );
        prev_vid = out.video.unwrap().w;
    }

    // 0 / tiny / NaN sizes across all view modes.
    for mode in [
        ViewMode::Full,
        ViewMode::VideoAndSubs,
        ViewMode::AudioAndSubs,
        ViewMode::SubsOnly,
    ] {
        let s = state_for_mode(mode);
        for &(w, h, dpi) in &[
            (0.0, 0.0, 1.0),
            (1.0, 1.0, 1.0),
            (10.0, 10.0, 1.0),
            (f32::NAN, 400.0, 1.0),
            (400.0, f32::NAN, 1.0),
            (f32::NAN, f32::NAN, f32::NAN),
        ] {
            let out = s.compute(w, h, dpi);
            let bw = if w.is_finite() { w.max(1.0) } else { 1.0 };
            let bh = if h.is_finite() { h.max(1.0) } else { 1.0 };
            assert_rects_valid(&out, bw, bh, "edge-size");
        }
    }
}

#[allow(clippy::too_many_lines)]
#[test]
fn n10_unchanged_when_space_is_enough() {
    let old_compute_sufficient = |s: &LayoutState, w: f32, h: f32| -> layout::ComputedLayout {
        let mins = MinPanelSizes::default();
        let sp = mins.splitter;
        let show_video = s.mode.shows_video() && !s.detached_video.detached;
        let show_audio = s.mode.shows_audio();
        let right_min_h = if show_audio {
            mins.audio_h + sp + mins.edit_h
        } else {
            mins.edit_h
        };
        let min_top_h = if show_video {
            mins.video_h.max(right_min_h)
        } else {
            right_min_h
        };
        let max_top_h = (h - sp - mins.grid_h).clamp(0.0, h);
        let lo_top_h = min_top_h.min(max_top_h);
        let top_h = (h * s.top_height_ratio).clamp(lo_top_h, max_top_h);
        let grid_y = top_h + sp;
        let grid = layout::Rect {
            x: 0.0,
            y: grid_y,
            w,
            h: h - grid_y,
        };
        let main_h_splitter = layout::Rect {
            x: 0.0,
            y: top_h,
            w,
            h: sp,
        };
        if show_video {
            let right_min_w = if show_audio { mins.audio_w } else { 200.0 };
            let max_vid_w = (w - sp - right_min_w).clamp(0.0, w);
            let vid_w = (w * s.video_width_ratio).clamp(mins.video_w.min(max_vid_w), max_vid_w);
            let video = layout::Rect {
                x: 0.0,
                y: 0.0,
                w: vid_w,
                h: top_h,
            };
            let top_v_splitter = layout::Rect {
                x: vid_w,
                y: 0.0,
                w: sp,
                h: top_h,
            };
            let rx = vid_w + sp;
            let rw = w - rx;
            if show_audio {
                let max_aud_h = top_h - sp - mins.edit_h;
                let aud_h = (top_h * s.audio_height_ratio).clamp(mins.audio_h, max_aud_h);
                let audio = layout::Rect {
                    x: rx,
                    y: 0.0,
                    w: rw,
                    h: aud_h,
                };
                let ae_split = layout::Rect {
                    x: rx,
                    y: aud_h,
                    w: rw,
                    h: sp,
                };
                let edit_box = layout::Rect {
                    x: rx,
                    y: aud_h + sp,
                    w: rw,
                    h: top_h - aud_h - sp,
                };
                layout::ComputedLayout {
                    video: Some(video),
                    audio: Some(audio),
                    edit_box,
                    grid,
                    main_h_splitter,
                    top_v_splitter: Some(top_v_splitter),
                    audio_edit_splitter: Some(ae_split),
                }
            } else {
                layout::ComputedLayout {
                    video: Some(video),
                    audio: None,
                    edit_box: layout::Rect {
                        x: rx,
                        y: 0.0,
                        w: rw,
                        h: top_h,
                    },
                    grid,
                    main_h_splitter,
                    top_v_splitter: Some(top_v_splitter),
                    audio_edit_splitter: None,
                }
            }
        } else if show_audio {
            let max_aud_h = top_h - sp - mins.edit_h;
            let aud_h = (top_h * s.audio_height_ratio).clamp(mins.audio_h, max_aud_h);
            let audio = layout::Rect {
                x: 0.0,
                y: 0.0,
                w,
                h: aud_h,
            };
            let ae_split = layout::Rect {
                x: 0.0,
                y: aud_h,
                w,
                h: sp,
            };
            let edit_box = layout::Rect {
                x: 0.0,
                y: aud_h + sp,
                w,
                h: top_h - aud_h - sp,
            };
            layout::ComputedLayout {
                video: None,
                audio: Some(audio),
                edit_box,
                grid,
                main_h_splitter,
                top_v_splitter: None,
                audio_edit_splitter: Some(ae_split),
            }
        } else {
            layout::ComputedLayout {
                video: None,
                audio: None,
                edit_box: layout::Rect {
                    x: 0.0,
                    y: 0.0,
                    w,
                    h: top_h,
                },
                grid,
                main_h_splitter,
                top_v_splitter: None,
                audio_edit_splitter: None,
            }
        }
    };

    for preset in [
        WorkspacePreset::Classic,
        WorkspacePreset::TimingFocus,
        WorkspacePreset::TypesettingFocus,
        WorkspacePreset::SubsOnly,
        WorkspacePreset::VideoAndSubs,
    ] {
        for mode in [
            ViewMode::Full,
            ViewMode::VideoAndSubs,
            ViewMode::AudioAndSubs,
            ViewMode::SubsOnly,
        ] {
            let mut s = LayoutState::from_preset(preset);
            s.mode = mode;
            s.video_aspect = None;
            for &(w, h) in &[(800.0, 600.0), (1280.0, 720.0), (1920.0, 1080.0)] {
                let got = s.compute(w, h, 1.0);
                let expected = old_compute_sufficient(&s, w, h);
                assert_eq!(
                    got, expected,
                    "mismatch when space is enough: preset={preset:?} mode={mode:?} ({w}x{h})"
                );
            }
        }
    }
}
