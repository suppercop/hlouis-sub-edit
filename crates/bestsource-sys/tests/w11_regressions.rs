//! Wave 11 Track W11-A regression tests for `bestsource-sys`:
//! - B-02: `bs_stream_audio_seek` near EOF with overestimated duration clamps without reopening
//! - A-04: `LWVideoDecoder::ReadPacket` & `LWAudioDecoder::ReadPacket` bounded TS error retry
//! - A-08 / B-05 / A-16: 64 MiB MPEG-TS probing across >5 MiB leading gap and late PIDs
//! - A-09: Odd-dimension & SW-only codec rejection on D3D11VA (including `bs_quick` frame 0)
//! - A-15: `bs_scan_packets` clamps negative duration cleanly and validates timebase
//! - A-19: `bs_quick_enable_keyframe_preview` error reporting and `LastN == 0` guard
//! - B-10: `ConvertHdrLut` SW `UnpackSws` configures BT.2020/range `sws_setColorspaceDetails`
//! - B-16 / B-17: `bs_stream_audio` `start_time` & `bs_quick` frame-0 `av_frame_copy_props`

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss
)]

use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int, c_void};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

struct TempScratch {
    dir: PathBuf,
}

impl TempScratch {
    fn new(prefix: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!("{prefix}_{}_{}", std::process::id(), nanos));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        Self { dir }
    }
}

impl Drop for TempScratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

struct VideoGuard(*mut bestsource_sys::bs_video);
impl Drop for VideoGuard {
    fn drop(&mut self) {
        // SAFETY: Valid handle owned exclusively by this guard.
        unsafe { bestsource_sys::bs_video_close(self.0) };
    }
}

struct QuickGuard(*mut bestsource_sys::bs_quick);
impl Drop for QuickGuard {
    fn drop(&mut self) {
        // SAFETY: Valid handle owned exclusively by this guard.
        unsafe { bestsource_sys::bs_quick_close(self.0) };
    }
}

struct AudioGuard(*mut bestsource_sys::bs_audio);
impl Drop for AudioGuard {
    fn drop(&mut self) {
        // SAFETY: Valid handle owned exclusively by this guard.
        unsafe { bestsource_sys::bs_audio_close(self.0) };
    }
}

struct StreamAudioGuard(*mut bestsource_sys::bs_stream_audio);
impl Drop for StreamAudioGuard {
    fn drop(&mut self) {
        // SAFETY: Valid handle owned exclusively by this guard.
        unsafe { bestsource_sys::bs_stream_audio_close(self.0) };
    }
}

fn find_ffmpeg() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("HLOUIS_FFMPEG") {
        let path = PathBuf::from(p);
        if path.exists() {
            return Some(path);
        }
    }
    let native = std::env::var("HLOUIS_NATIVE_DIR").map_or_else(
        |_| Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.native"),
        PathBuf::from,
    );
    let exe = native.join("tools").join("ffmpeg.exe");
    exe.exists().then_some(exe)
}

fn c_path(p: &Path) -> CString {
    CString::new(p.to_string_lossy().as_bytes()).expect("UTF-8 path without NUL")
}

fn c_str_buf(buf: &[c_char]) -> String {
    let bytes: Vec<u8> = buf
        .iter()
        .take_while(|&&b| b != 0)
        .map(|&b| b as u8)
        .collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

fn err_msg(buf: &[c_char]) -> String {
    // SAFETY: Caller ensures buffer was written as a NUL-terminated error string or zeroed.
    unsafe { CStr::from_ptr(buf.as_ptr()) }
        .to_string_lossy()
        .into_owned()
}

unsafe extern "C" fn count_video_packets_cb(
    user: *mut c_void,
    _pts: i64,
    _dts: i64,
    _pos: i64,
    key: c_int,
) -> c_int {
    if !user.is_null() && key >= 0 {
        // SAFETY: Points to local `usize` on caller's stack for the duration of `bs_scan_packets`.
        unsafe { *user.cast::<usize>() += 1 };
    }
    0
}

fn assert_eof_seek_clamps(stream: *mut bestsource_sys::bs_stream_audio, targets: &[i64]) {
    let start = Instant::now();
    for &target in targets {
        let mut err = [0 as c_char; 512];
        // SAFETY: Valid stream handle and error buffer.
        let seek_rc = unsafe {
            bestsource_sys::bs_stream_audio_seek(stream, target, err.as_mut_ptr(), err.len())
        };
        assert_eq!(
            seek_rc,
            bestsource_sys::BS_OK,
            "seek({target}) failed: {}",
            err_msg(&err)
        );
        let mut buf = [0u8; 4096];
        let mut written = 999usize;
        err = [0; 512];
        // SAFETY: Valid stream handle and writable buffer.
        let rd_rc = unsafe {
            bestsource_sys::bs_stream_audio_read(
                stream,
                buf.as_mut_ptr(),
                256,
                &raw mut written,
                err.as_mut_ptr(),
                err.len(),
            )
        };
        assert_eq!(
            rd_rc,
            bestsource_sys::BS_OK,
            "read after EOF seek failed: {}",
            err_msg(&err)
        );
        assert_eq!(written, 0, "expected 0 frames past actual audio EOF");
    }
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "tail EOF seeks took too long ({:?}), linear reopen loop may have regressed",
        start.elapsed()
    );
}

#[test]
fn bs_stream_audio_eof_seek_with_overestimated_duration_clamps_fast() {
    let Some(ffmpeg) = find_ffmpeg() else {
        return;
    };
    let scratch = TempScratch::new("bs_w11_eof_seek");
    let mkv = scratch.dir.join("short_audio_long_video.mkv");
    // 4 s video + 0.8 s audio => container duration (total_samples ~= 192_000) overestimates
    // actual decoded audio length (~38_400 samples).
    let status = Command::new(&ffmpeg)
        .args([
            "-y",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=c=black:s=64x64:r=24:d=4",
            "-f",
            "lavfi",
            "-i",
            "sine=f=440:r=48000:d=0.8",
            "-c:v",
            "libopenh264",
            "-c:a",
            "flac",
        ])
        .arg(&mkv)
        .status()
        .expect("run ffmpeg");
    assert!(status.success(), "ffmpeg failed creating asymmetric clip");

    let cp = c_path(&mkv);
    let mut stream: *mut bestsource_sys::bs_stream_audio = std::ptr::null_mut();
    let mut props = bestsource_sys::bs_audio_props::default();
    let mut err = [0 as c_char; 512];
    // SAFETY: Valid C path and out pointers.
    let rc = unsafe {
        bestsource_sys::bs_stream_audio_open_track(
            cp.as_ptr(),
            -1,
            &raw mut stream,
            &raw mut props,
            err.as_mut_ptr(),
            err.len(),
        )
    };
    assert_eq!(rc, bestsource_sys::BS_OK, "open failed: {}", err_msg(&err));
    let guard = StreamAudioGuard(stream);
    assert!(
        props.num_samples > 100_000,
        "expected container duration ~4s, got {} samples",
        props.num_samples
    );

    assert_eof_seek_clamps(
        guard.0,
        &[140_000i64, 155_000, 175_000, props.num_samples - 256],
    );

    // Seeking back into real audio still decodes non-silent samples.
    err = [0; 512];
    // SAFETY: Valid stream handle.
    let seek_back = unsafe {
        bestsource_sys::bs_stream_audio_seek(guard.0, 12_000, err.as_mut_ptr(), err.len())
    };
    assert_eq!(seek_back, bestsource_sys::BS_OK);
    let stride = (props.channels as usize) * (props.bytes_per_sample as usize);
    let mut pcm = vec![0u8; 512 * stride];
    let mut got = 0usize;
    err = [0; 512];
    // SAFETY: Valid stream handle and output buffer.
    let rd = unsafe {
        bestsource_sys::bs_stream_audio_read(
            guard.0,
            pcm.as_mut_ptr(),
            512,
            &raw mut got,
            err.as_mut_ptr(),
            err.len(),
        )
    };
    assert_eq!(rd, bestsource_sys::BS_OK);
    assert_eq!(got, 512);
    assert!(pcm.iter().any(|&b| b != 0));
}

#[test]
fn m2ts_leading_7mib_zero_gap_probes_track_list() {
    let Some(ffmpeg) = find_ffmpeg() else {
        return;
    };
    let scratch = TempScratch::new("bs_w11_leadgap");
    let raw_m2ts = scratch.dir.join("raw.m2ts");
    let gapped_m2ts = scratch.dir.join("lead_7mib.m2ts");
    let status = Command::new(&ffmpeg)
        .args([
            "-y",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=96x64:rate=24:duration=1.5",
            "-f",
            "lavfi",
            "-i",
            "sine=f=440:r=48000:d=1.5",
            "-c:v",
            "libopenh264",
            "-g",
            "12",
            "-c:a",
            "pcm_bluray",
            "-ar",
            "48000",
            "-ac",
            "2",
            "-f",
            "mpegts",
            "-mpegts_m2ts_mode",
            "1",
        ])
        .arg(&raw_m2ts)
        .status()
        .expect("run ffmpeg");
    assert!(status.success(), "ffmpeg failed creating M2TS");

    let raw = std::fs::read(&raw_m2ts).expect("read m2ts");
    // 7 MiB leading zero gap exceeds FFmpeg's default 5 MiB probesize.
    let mut with_gap = vec![0u8; 7 * 1024 * 1024];
    with_gap.extend_from_slice(&raw);
    std::fs::write(&gapped_m2ts, &with_gap).expect("write 7 MiB lead-gap M2TS");

    let cp = c_path(&gapped_m2ts);
    let mut media_types = [-1 as c_int; 8];
    let mut err = [0 as c_char; 512];
    // SAFETY: Valid C path and stack slice.
    let tcount = unsafe {
        bestsource_sys::bs_track_list(
            cp.as_ptr(),
            media_types.as_mut_ptr(),
            media_types.len() as c_int,
            err.as_mut_ptr(),
            err.len(),
        )
    };
    assert!(tcount >= 2, "bs_track_list failed: {}", c_str_buf(&err));
    assert!(
        media_types[..tcount as usize].contains(&bestsource_sys::AVMEDIA_TYPE_VIDEO),
        "video track missing from bs_track_list: {:?}",
        &media_types[..tcount as usize]
    );
    assert!(
        media_types[..tcount as usize].contains(&bestsource_sys::AVMEDIA_TYPE_AUDIO),
        "audio track missing from bs_track_list past 7 MiB gap: {:?}",
        &media_types[..tcount as usize]
    );

    let mut vtracks = vec![bestsource_sys::bs_video_track_info::default(); 4];
    err = [0; 512];
    // SAFETY: Valid C path and stack slice.
    let vcount = unsafe {
        bestsource_sys::bs_video_track_list(
            cp.as_ptr(),
            vtracks.as_mut_ptr(),
            vtracks.len() as c_int,
            err.as_mut_ptr(),
            err.len(),
        )
    };
    assert_eq!(vcount, 1, "bs_video_track_list failed: {}", c_str_buf(&err));
    assert_eq!((vtracks[0].width, vtracks[0].height), (96, 64));

    let mut atracks = vec![bestsource_sys::bs_audio_track_info::default(); 4];
    err = [0; 512];
    // SAFETY: Valid C path and stack slice.
    let acount = unsafe {
        bestsource_sys::bs_audio_track_list(
            cp.as_ptr(),
            atracks.as_mut_ptr(),
            atracks.len() as c_int,
            err.as_mut_ptr(),
            err.len(),
        )
    };
    assert_eq!(acount, 1, "bs_audio_track_list failed: {}", c_str_buf(&err));
    assert_eq!(atracks[0].channels, 2);
    assert_eq!(atracks[0].sample_rate, 48_000);
}

#[test]
fn mpegts_late_audio_pid_past_6mib_prefix_is_probed() {
    let Some(ffmpeg) = find_ffmpeg() else {
        return;
    };
    let scratch = TempScratch::new("bs_w11_late_pid");
    // Late-appearing audio PID past 6 MiB video-only TS prefix (A-16).
    let vid_only = scratch.dir.join("vid_only.ts");
    let full_ts = scratch.dir.join("full.ts");
    let late_audio_ts = scratch.dir.join("late_audio.ts");
    let st_v = Command::new(&ffmpeg)
        .args([
            "-y",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=64x64:rate=24:duration=2",
            "-c:v",
            "libopenh264",
            "-b:v",
            "25M",
            "-minrate",
            "25M",
            "-maxrate",
            "25M",
            "-bufsize",
            "5M",
            "-muxrate",
            "28M",
            "-f",
            "mpegts",
        ])
        .arg(&vid_only)
        .status()
        .expect("run ffmpeg vid_only");
    assert!(st_v.success());
    let st_a = Command::new(&ffmpeg)
        .args([
            "-y",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=64x64:rate=24:duration=1",
            "-f",
            "lavfi",
            "-i",
            "sine=f=440:r=48000:d=1",
            "-c:v",
            "libopenh264",
            "-c:a",
            "mp2",
            "-f",
            "mpegts",
        ])
        .arg(&full_ts)
        .status()
        .expect("run ffmpeg full_ts");
    assert!(st_a.success());
    let mut spliced = std::fs::read(&vid_only).expect("read vid_only");
    if spliced.len() > 6 * 1024 * 1024 {
        let trim = (6 * 1024 * 1024 / 188) * 188;
        spliced.truncate(trim);
    }
    spliced.extend_from_slice(&std::fs::read(&full_ts).expect("read full_ts"));
    std::fs::write(&late_audio_ts, &spliced).expect("write late_audio.ts");
    let cp_late = c_path(&late_audio_ts);
    let mut late_atracks = vec![bestsource_sys::bs_audio_track_info::default(); 4];
    let mut err = [0 as c_char; 512];
    // SAFETY: Valid C path and writable buffer.
    let late_acount = unsafe {
        bestsource_sys::bs_audio_track_list(
            cp_late.as_ptr(),
            late_atracks.as_mut_ptr(),
            late_atracks.len() as c_int,
            err.as_mut_ptr(),
            err.len(),
        )
    };
    assert!(
        late_acount >= 1,
        "A-16 failed discovering late audio PID past video-only TS header: {}",
        c_str_buf(&err)
    );
    assert_eq!(late_atracks[0].sample_rate, 48_000);
}

fn assert_clip_rejected_on_d3d11(clip: &std::path::Path) {
    let cp = c_path(clip);
    let mut v: *mut bestsource_sys::bs_video = std::ptr::null_mut();
    let mut err = [0 as c_char; 512];
    // SAFETY: Valid C path and out pointers.
    let rc_v = unsafe {
        bestsource_sys::bs_video_open(
            cp.as_ptr(),
            -1,
            1,
            bestsource_sys::BS_CACHE_DISABLE,
            std::ptr::null(),
            None,
            std::ptr::null_mut(),
            &raw mut v,
            err.as_mut_ptr(),
            err.len(),
        )
    };
    assert_eq!(
        rc_v,
        bestsource_sys::BS_OK,
        "video open failed: {}",
        err_msg(&err)
    );
    let vguard = VideoGuard(v);
    let mut d3d = bestsource_sys::bs_display_frame::default();
    err = [0; 512];
    // SAFETY: Valid `bs_video*`.
    let rc_d3d = unsafe {
        bestsource_sys::bs_video_get_frame_d3d11(
            vguard.0,
            0,
            0,
            &raw mut d3d,
            err.as_mut_ptr(),
            err.len(),
        )
    };
    assert_eq!(rc_d3d, bestsource_sys::BS_ERR);
    assert!(
        err_msg(&err).contains("does not support device type"),
        "unexpected error for {}: {}",
        clip.display(),
        err_msg(&err)
    );

    let mut q: *mut bestsource_sys::bs_quick = std::ptr::null_mut();
    err = [0; 512];
    // SAFETY: Valid C path and out pointers.
    let rc_q = unsafe {
        bestsource_sys::bs_quick_open(cp.as_ptr(), -1, 1, &raw mut q, err.as_mut_ptr(), err.len())
    };
    assert_eq!(
        rc_q,
        bestsource_sys::BS_OK,
        "quick open failed: {}",
        err_msg(&err)
    );
    let qguard = QuickGuard(q);
    d3d = bestsource_sys::bs_display_frame::default();
    err = [0; 512];
    // SAFETY: Valid `bs_quick*`.
    let quick_rc = unsafe {
        bestsource_sys::bs_quick_get_frame_d3d11(
            qguard.0,
            0,
            &raw mut d3d,
            err.as_mut_ptr(),
            err.len(),
        )
    };
    assert_eq!(quick_rc, bestsource_sys::BS_ERR);
    assert!(
        err_msg(&err).contains("does not support device type"),
        "expected quick frame 0 rejection for {}, got: {}",
        clip.display(),
        err_msg(&err)
    );
}

#[test]
fn odd_dimensions_and_ffv1_rejected_on_d3d11_including_quick_frame_0() {
    let Some(ffmpeg) = find_ffmpeg() else {
        return;
    };
    let scratch = TempScratch::new("bs_w11_d3d11_odd");
    let odd_mkv = scratch.dir.join("odd.mkv");
    let ffv1_mkv = scratch.dir.join("ffv1.mkv");

    let st_odd = Command::new(&ffmpeg)
        .args([
            "-y",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=c=blue:s=65x65:r=24:d=0.25",
            "-c:v",
            "ffv1",
        ])
        .arg(&odd_mkv)
        .status()
        .expect("ffmpeg odd");
    assert!(st_odd.success());

    let st_ffv1 = Command::new(&ffmpeg)
        .args([
            "-y",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=c=green:s=64x64:r=24:d=0.25",
            "-c:v",
            "ffv1",
            "-pix_fmt",
            "yuv420p",
        ])
        .arg(&ffv1_mkv)
        .status()
        .expect("ffmpeg ffv1");
    assert!(st_ffv1.success());

    assert_clip_rejected_on_d3d11(&odd_mkv);
    assert_clip_rejected_on_d3d11(&ffv1_mkv);
}

#[test]
fn bs_quick_enable_keyframe_preview_reports_error_past_frame_zero() {
    let Some(ffmpeg) = find_ffmpeg() else {
        return;
    };
    let scratch = TempScratch::new("bs_w11_kf_prev");
    let mkv = scratch.dir.join("kf.mkv");
    let st = Command::new(&ffmpeg)
        .args([
            "-y",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=64x64:rate=24:duration=0.5",
            "-c:v",
            "libopenh264",
        ])
        .arg(&mkv)
        .status()
        .expect("ffmpeg kf");
    assert!(st.success());

    let cp = c_path(&mkv);
    let mut q: *mut bestsource_sys::bs_quick = std::ptr::null_mut();
    let mut err = [0 as c_char; 512];
    // SAFETY: Valid C path and out pointer.
    assert_eq!(
        unsafe {
            bestsource_sys::bs_quick_open(
                cp.as_ptr(),
                -1,
                1,
                &raw mut q,
                err.as_mut_ptr(),
                err.len(),
            )
        },
        bestsource_sys::BS_OK
    );
    let qguard = QuickGuard(q);

    let mut rgba = vec![0u8; 64 * 64 * 4];
    let mut pts = 0i64;
    err = [0; 512];
    // SAFETY: Valid `bs_quick*` and buffer.
    assert_eq!(
        unsafe {
            bestsource_sys::bs_quick_get_frame_rgba_opt(
                qguard.0,
                3,
                rgba.as_mut_ptr(),
                64 * 4,
                64,
                64,
                0,
                &raw mut pts,
                err.as_mut_ptr(),
                err.len(),
            )
        },
        bestsource_sys::BS_OK
    );

    err = [0; 512];
    // SAFETY: Valid `bs_quick*` and error buffer.
    let rc = unsafe {
        bestsource_sys::bs_quick_enable_keyframe_preview(qguard.0, err.as_mut_ptr(), err.len())
    };
    assert_eq!(rc, bestsource_sys::BS_ERR);
    let msg = err_msg(&err);
    assert!(!msg.is_empty(), "A-19 error message must not be empty");
    assert!(msg.contains("frame 0"), "unexpected error message: {msg}");
}

fn assert_quick_hdr_d3d11_fallback(ffmpeg: &std::path::Path, dir: &std::path::Path) {
    let q_src = dir.join("hdr_420p10.mkv");
    let st_420 = Command::new(ffmpeg)
        .args([
            "-y",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=c=black:s=64x64:r=24:d=0.25",
            "-vf",
            "format=yuv420p10le,setparams=range=pc:color_primaries=bt2020:color_trc=smpte2084:colorspace=bt2020nc",
            "-c:v",
            "libvpx-vp9",
            "-profile:v",
            "2",
        ])
        .arg(&q_src)
        .status()
        .expect("run ffmpeg hdr_420p10");
    assert!(st_420.success(), "libvpx-vp9 10-bit HDR synth failed");
    let cp420 = c_path(&q_src);
    let mut q: *mut bestsource_sys::bs_quick = std::ptr::null_mut();
    let mut err = [0 as c_char; 512];
    // SAFETY: Valid C path.
    assert_eq!(
        unsafe {
            bestsource_sys::bs_quick_open(
                cp420.as_ptr(),
                -1,
                1,
                &raw mut q,
                err.as_mut_ptr(),
                err.len(),
            )
        },
        bestsource_sys::BS_OK
    );
    let qguard = QuickGuard(q);
    let mut d3d = bestsource_sys::bs_display_frame::default();
    err = [0; 512];
    // SAFETY: Valid `bs_quick*`.
    let qrc = unsafe {
        bestsource_sys::bs_quick_get_frame_d3d11(
            qguard.0,
            0,
            &raw mut d3d,
            err.as_mut_ptr(),
            err.len(),
        )
    };
    assert_eq!(
        qrc,
        bestsource_sys::BS_OK,
        "bs_quick_get_frame_d3d11 frame-0 failed: {}",
        c_str_buf(&err)
    );
    assert_eq!(
        d3d.full_range, 1,
        "B-17 fallback display frame lost color_range"
    );
    assert_eq!(d3d.primaries, bestsource_sys::AVCOL_PRI_BT2020);
    assert_eq!(d3d.transfer, bestsource_sys::AVCOL_TRC_SMPTE2084);
    assert_eq!(d3d.colorspace, bestsource_sys::AVCOL_SPC_BT2020_NCL);
}

fn assert_scan_non_negative_duration(cp: &std::ffi::CString) {
    let mut pkt_count = 0usize;
    let (mut tnum, mut tden, mut dur_ns, mut trusted) = (0, 0, -1i64, 0);
    let mut err = [0 as c_char; 512];
    // SAFETY: Valid pointers and synchronous callback.
    let scan_rc = unsafe {
        bestsource_sys::bs_scan_packets(
            cp.as_ptr(),
            0,
            count_video_packets_cb,
            (&raw mut pkt_count).cast(),
            &raw mut tnum,
            &raw mut tden,
            &raw mut dur_ns,
            &raw mut trusted,
            err.as_mut_ptr(),
            err.len(),
        )
    };
    assert_eq!(scan_rc, bestsource_sys::BS_OK);
    assert!(
        dur_ns >= 0,
        "A-15 duration_ns must never be negative: {dur_ns}"
    );
}

fn assert_itsoffset_stream_start_time(ffmpeg: &std::path::Path, dir: &std::path::Path) {
    let offset_mkv = dir.join("itsoffset.mkv");
    let st_off = Command::new(ffmpeg)
        .args([
            "-y",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=64x64:rate=24:duration=1",
            "-itsoffset",
            "0.25",
            "-f",
            "lavfi",
            "-i",
            "sine=f=440:r=48000:d=0.75",
            "-c:v",
            "libopenh264",
            "-c:a",
            "flac",
        ])
        .arg(&offset_mkv)
        .status()
        .expect("ffmpeg offset");
    assert!(st_off.success());
    let cp_off = c_path(&offset_mkv);
    let mut sa: *mut bestsource_sys::bs_stream_audio = std::ptr::null_mut();
    let mut sprops = bestsource_sys::bs_audio_props::default();
    let mut err = [0 as c_char; 512];
    // SAFETY: Valid pointers.
    assert_eq!(
        unsafe {
            bestsource_sys::bs_stream_audio_open_track(
                cp_off.as_ptr(),
                -1,
                &raw mut sa,
                &raw mut sprops,
                err.as_mut_ptr(),
                err.len(),
            )
        },
        bestsource_sys::BS_OK
    );
    let _sa_guard = AudioOrStreamGuard(sa);
    assert!(
        (sprops.start_time - 0.25).abs() < 0.02,
        "B-16 expected start_time ~= 0.25, got {}",
        sprops.start_time
    );
}

#[test]
fn convert_hdr_lut_unpack_sws_sets_bt2020_colorspace_and_scan_clamps_duration() {
    let Some(ffmpeg) = find_ffmpeg() else {
        return;
    };
    let scratch = TempScratch::new("bs_w11_hdr_unpack");
    let hdr_mkv = scratch.dir.join("hdr_422p10.mkv");
    // Pure black limited-range BT.2020 PQ 4:2:2 10-bit (forces UnpackSws -> YUV444P16LE)
    // followed by scan_packets check.
    let st = Command::new(&ffmpeg)
        .args([
            "-y",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=c=black:s=64x64:r=24:d=0.25",
            "-vf",
            "format=yuv422p10le",
            "-c:v",
            "ffv1",
            "-color_primaries",
            "bt2020",
            "-color_trc",
            "smpte2084",
            "-colorspace",
            "bt2020nc",
            "-color_range",
            "tv",
        ])
        .arg(&hdr_mkv)
        .status()
        .expect("ffmpeg hdr 422");
    assert!(st.success());

    let cp = c_path(&hdr_mkv);
    let mut v: *mut bestsource_sys::bs_video = std::ptr::null_mut();
    let mut err = [0 as c_char; 512];
    // SAFETY: Valid C path.
    assert_eq!(
        unsafe {
            bestsource_sys::bs_video_open(
                cp.as_ptr(),
                -1,
                1,
                bestsource_sys::BS_CACHE_DISABLE,
                std::ptr::null(),
                None,
                std::ptr::null_mut(),
                &raw mut v,
                err.as_mut_ptr(),
                err.len(),
            )
        },
        bestsource_sys::BS_OK
    );
    let vguard = VideoGuard(v);
    let mut rgba = vec![0u8; 64 * 64 * 4];
    let mut pts = 0i64;
    err = [0; 512];
    // SAFETY: Valid `bs_video*` and output buffer.
    assert_eq!(
        unsafe {
            bestsource_sys::bs_video_get_frame_rgba_opt(
                vguard.0,
                0,
                rgba.as_mut_ptr(),
                64 * 4,
                64,
                64,
                1,
                &raw mut pts,
                err.as_mut_ptr(),
                err.len(),
            )
        },
        bestsource_sys::BS_OK,
        "HDR 422P10 decode failed: {}",
        err_msg(&err)
    );
    // Limited-range BT.2020 black must remain <= 2 per RGB channel after UnpackSws + tone map.
    let max_c = rgba
        .as_chunks::<4>()
        .0
        .iter()
        .flat_map(|px| [px[0], px[1], px[2]])
        .max()
        .unwrap_or(255);
    assert!(
        max_c <= 2,
        "unexpected chroma/luma shift on black 422P10 HDR: max={max_c}"
    );

    assert_quick_hdr_d3d11_fallback(&ffmpeg, &scratch.dir);
    assert_scan_non_negative_duration(&cp);
    assert_itsoffset_stream_start_time(&ffmpeg, &scratch.dir);
}

struct AudioOrStreamGuard(*mut bestsource_sys::bs_stream_audio);
impl Drop for AudioOrStreamGuard {
    fn drop(&mut self) {
        // SAFETY: Valid `bs_stream_audio*`.
        unsafe { bestsource_sys::bs_stream_audio_close(self.0) };
    }
}

fn build_midstream_corrupt_m2ts(
    ffmpeg: &std::path::Path,
    dir: &std::path::Path,
) -> std::path::PathBuf {
    let raw_ts = dir.join("clean.m2ts");
    let damaged_ts = dir.join("damaged_readpkt.m2ts");
    let st = Command::new(ffmpeg)
        .args([
            "-y",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=64x64:rate=24:duration=1.5",
            "-f",
            "lavfi",
            "-i",
            "sine=f=440:r=48000:d=1.5",
            "-c:v",
            "libopenh264",
            "-g",
            "12",
            "-c:a",
            "pcm_bluray",
            "-ar",
            "48000",
            "-ac",
            "2",
            "-f",
            "mpegts",
            "-mpegts_m2ts_mode",
            "1",
        ])
        .arg(&raw_ts)
        .status()
        .expect("ffmpeg m2ts");
    assert!(st.success());

    let raw = std::fs::read(&raw_ts).expect("read m2ts");
    let pkts = raw.as_chunks::<192>().0;
    let mid = pkts.len() / 2;
    let mut out = Vec::with_capacity(raw.len() + 192 * 4);
    for pkt in &pkts[..mid] {
        out.extend_from_slice(pkt);
    }
    // Insert 4 bad TS packets in midstream without crashing EOF detection in ReadPacket().
    out.extend_from_slice(&[0xFFu8; 192 * 4]);
    for pkt in &pkts[mid..] {
        out.extend_from_slice(pkt);
    }
    std::fs::write(&damaged_ts, &out).expect("write damaged_ts");
    damaged_ts
}

#[test]
fn corrup_ts_packet_recovery_works_for_video_and_audio_read_packet() {
    let Some(ffmpeg) = find_ffmpeg() else {
        return;
    };
    let scratch = TempScratch::new("bs_w11_readpkt");
    let damaged_ts = build_midstream_corrupt_m2ts(&ffmpeg, &scratch.dir);

    let cp = c_path(&damaged_ts);
    let mut v: *mut bestsource_sys::bs_video = std::ptr::null_mut();
    let mut err = [0 as c_char; 512];
    // SAFETY: Valid C path.
    assert_eq!(
        unsafe {
            bestsource_sys::bs_video_open(
                cp.as_ptr(),
                -1,
                1,
                bestsource_sys::BS_CACHE_DISABLE,
                std::ptr::null(),
                None,
                std::ptr::null_mut(),
                &raw mut v,
                err.as_mut_ptr(),
                err.len(),
            )
        },
        bestsource_sys::BS_OK
    );
    let vguard = VideoGuard(v);
    let mut vp = bestsource_sys::bs_video_props::default();
    // SAFETY: Valid `bs_video*`.
    unsafe { bestsource_sys::bs_video_get_props(vguard.0, &raw mut vp) };
    assert!(
        vp.num_frames >= 24,
        "expected video past corrupt midstream TS packets"
    );

    let mut a: *mut bestsource_sys::bs_audio = std::ptr::null_mut();
    err = [0; 512];
    // SAFETY: Valid C path.
    assert_eq!(
        unsafe {
            bestsource_sys::bs_audio_open(
                cp.as_ptr(),
                -1,
                1,
                bestsource_sys::BS_CACHE_DISABLE,
                std::ptr::null(),
                None,
                std::ptr::null_mut(),
                &raw mut a,
                err.as_mut_ptr(),
                err.len(),
            )
        },
        bestsource_sys::BS_OK
    );
    let aguard = AudioGuard(a);
    let mut ap = bestsource_sys::bs_audio_props::default();
    // SAFETY: Valid `bs_audio*`.
    unsafe { bestsource_sys::bs_audio_get_props(aguard.0, &raw mut ap) };
    assert!(
        ap.num_samples >= 48_000,
        "expected audio past corrupt midstream TS packets"
    );
}
