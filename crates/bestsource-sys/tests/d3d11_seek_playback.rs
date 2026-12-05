//! Regression test for `BestSource` D3D11VA interleaved non-playback seeks and sequential
//! playback across multi-GOP boundaries (prevents `BestVideoFrame` null/hollow frame `0xC0000005`),
//! plus silent software fallback classification on unsupported 10-bit profiles.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::ffi::CString;
use std::os::raw::{c_char, c_int};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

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
        if !self.0.is_null() {
            // SAFETY: `self.0` was returned by `bs_video_open_with_partial`.
            unsafe { bestsource_sys::bs_video_close(self.0) };
        }
    }
}

fn find_ffmpeg() -> Option<PathBuf> {
    let found = find_ffmpeg_inner();
    assert!(
        found.is_some()
            || (std::env::var_os("HLOUIS_NATIVE_DIR").is_none()
                && std::env::var_os("CI").is_none()),
        "ffmpeg must be present when HLOUIS_NATIVE_DIR or CI is set"
    );
    found
}

fn find_ffmpeg_inner() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("HLOUIS_FFMPEG") {
        let exe = PathBuf::from(p);
        if exe.is_file() {
            return Some(exe);
        }
    }
    if let Ok(native_dir) = std::env::var("HLOUIS_NATIVE_DIR") {
        for rel in [
            "tools/ffmpeg.exe",
            "tools/ffmpeg",
            "bin/ffmpeg.exe",
            "bin/ffmpeg",
        ] {
            let exe = Path::new(&native_dir).join(rel);
            if exe.is_file() {
                return Some(exe);
            }
        }
    }
    let fallback_tools =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.native/tools/ffmpeg.exe");
    if fallback_tools.is_file() {
        return Some(fallback_tools);
    }
    if let Ok(out) = Command::new("ffmpeg").arg("-version").output()
        && out.status.success()
    {
        return Some(PathBuf::from("ffmpeg"));
    }
    None
}

fn c_str_buf(err: &[c_char]) -> String {
    let len = err.iter().position(|&c| c == 0).unwrap_or(err.len());
    let bytes: Vec<u8> = err[..len].iter().map(|&c| c.cast_unsigned()).collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

fn open_bs_video(path: &Path, threads: c_int) -> (VideoGuard, bestsource_sys::bs_video_props) {
    let c_path = CString::new(path.to_string_lossy().as_bytes()).expect("c_path");
    let mut handle: *mut bestsource_sys::bs_video = std::ptr::null_mut();
    let mut err = [0 as c_char; 512];
    // SAFETY: valid C path string and stack pointers.
    let rc = unsafe {
        bestsource_sys::bs_video_open_with_partial(
            c_path.as_ptr(),
            -1,
            threads,
            bestsource_sys::BS_CACHE_DISABLE,
            std::ptr::null(),
            std::ptr::null_mut(),
            None,
            std::ptr::null_mut(),
            &raw mut handle,
            err.as_mut_ptr(),
            err.len(),
        )
    };
    assert_eq!(
        rc,
        bestsource_sys::BS_OK,
        "open failed: {}",
        c_str_buf(&err)
    );
    assert!(!handle.is_null());
    let guard = VideoGuard(handle);
    let mut props = bestsource_sys::bs_video_props::default();
    // SAFETY: `guard.0` is an open `bs_video*`.
    unsafe { bestsource_sys::bs_video_get_props(guard.0, &raw mut props) };
    (guard, props)
}

fn synthesize_h264_clip(ffmpeg: &Path, out: &Path) -> bool {
    for codec in ["libopenh264", "libx264"] {
        let status = Command::new(ffmpeg)
            .args([
                "-y",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=320x180:rate=24:duration=4",
                "-c:v",
                codec,
                "-pix_fmt",
                "yuv420p",
                "-g",
                "12",
                "-an",
            ])
            .arg(out)
            .status();
        if status.is_ok_and(|s| s.success()) {
            return true;
        }
    }
    false
}

fn synthesize_10bit_clip(ffmpeg: &Path, out: &Path) -> bool {
    let has_x264 = Command::new(ffmpeg)
        .args(["-hide_banner", "-encoders"])
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).contains("libx264"));
    if has_x264
        && Command::new(ffmpeg)
            .args([
                "-y",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=128x72:rate=24:duration=1",
                "-c:v",
                "libx264",
                "-profile:v",
                "high10",
                "-pix_fmt",
                "yuv420p10le",
                "-an",
            ])
            .arg(out)
            .status()
            .is_ok_and(|s| s.success())
    {
        return true;
    }
    Command::new(ffmpeg)
        .args([
            "-y",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=128x72:rate=24:duration=1",
            "-c:v",
            "ffv1",
            "-pix_fmt",
            "yuv420p10le",
            "-an",
        ])
        .arg(out)
        .status()
        .is_ok_and(|s| s.success())
}

#[test]
fn d3d11_interleaved_seek_and_sequential_playback_does_not_crash_on_hollow_frames() {
    let Some(ffmpeg) = find_ffmpeg() else {
        return;
    };
    let scratch = TempScratch::new("bs_d3d11_interleaved");
    let video_path = scratch.dir.join("multi_gop.mkv");
    assert!(
        synthesize_h264_clip(&ffmpeg, &video_path),
        "ffmpeg failed synthesizing multi-GOP H.264 MKV"
    );

    let (guard, props) = open_bs_video(&video_path, 2);
    assert!(props.num_frames >= 70);

    // Interleave out-of-order non-playback seeks (`playback = 0`) followed by forward sequential
    // playback steps (`playback = 1`) across GOPs to exercise `MatchFrames` + `FrameCache`.
    let seek_anchors = [40_i64, 15, 65, 28, 52];
    let mut frame = bestsource_sys::bs_display_frame::default();
    let w = usize::try_from(props.width).expect("positive width");
    let h = usize::try_from(props.height).expect("positive height");
    let mut sw_rgba = vec![0u8; w * h * 4];
    let mut pts_out: i64 = 0;

    let mut hw_frames = 0usize;
    let mut sw_fallbacks = 0usize;
    for &anchor in &seek_anchors {
        for offset in 0..8_i64 {
            let n = (anchor + offset).min(props.num_frames - 1);
            let playback: c_int = i32::from(offset > 0);
            let mut err = [0 as c_char; 512];
            // SAFETY: valid open video handle and stack output struct.
            let d_rc = unsafe {
                bestsource_sys::bs_video_get_frame_d3d11(
                    guard.0,
                    n,
                    playback,
                    &raw mut frame,
                    err.as_mut_ptr(),
                    err.len(),
                )
            };
            if d_rc == bestsource_sys::BS_OK {
                hw_frames += 1;
                assert!(!frame.planes[0].is_null(), "frame {n} plane 0 null");
                assert!(!frame.planes[1].is_null(), "frame {n} plane 1 null");
                assert_eq!(frame.width, props.width);
                assert_eq!(frame.height, props.height);
            } else {
                sw_fallbacks += 1;
                // Headless CI or fallback must never crash (`0xC0000005`); SW path succeeds cleanly.
                let msg = c_str_buf(&err);
                assert!(!msg.is_empty(), "error message must not be empty");
                err = [0; 512];
                // SAFETY: valid open video handle and RGBA buffer.
                let sw_rc = unsafe {
                    bestsource_sys::bs_video_get_frame_rgba(
                        guard.0,
                        n,
                        sw_rgba.as_mut_ptr(),
                        (props.width as isize) * 4,
                        props.width,
                        props.height,
                        &raw mut pts_out,
                        err.as_mut_ptr(),
                        err.len(),
                    )
                };
                assert_eq!(
                    sw_rc,
                    bestsource_sys::BS_OK,
                    "SW decode failed after D3D11 path on frame {n}: {}",
                    c_str_buf(&err)
                );
            }
        }
    }
    assert_eq!(hw_frames + sw_fallbacks, seek_anchors.len() * 8);
    eprintln!("d3d11_interleaved: hw_frames={hw_frames}, sw_fallbacks={sw_fallbacks}");
}

#[test]
fn unsupported_10bit_codec_reports_unsupported_hw_codec_and_decodes_sw() {
    let Some(ffmpeg) = find_ffmpeg() else {
        return;
    };
    let scratch = TempScratch::new("bs_10bit_fallback");
    let video_path = scratch.dir.join("hi10p_or_10bit.mkv");
    if !synthesize_10bit_clip(&ffmpeg, &video_path) {
        return;
    }

    let (guard, props) = open_bs_video(&video_path, 1);
    let mut frame = bestsource_sys::bs_display_frame::default();
    let mut err = [0 as c_char; 512];
    // SAFETY: valid handle.
    let d_rc = unsafe {
        bestsource_sys::bs_video_get_frame_d3d11(
            guard.0,
            0,
            0,
            &raw mut frame,
            err.as_mut_ptr(),
            err.len(),
        )
    };
    assert_ne!(d_rc, bestsource_sys::BS_OK);
    let msg = c_str_buf(&err);
    assert!(
        msg.contains("does not support device type") || msg.contains("could not create a D3D11VA"),
        "unexpected D3D11 10-bit unsupported error (would emit noisy warning): {msg}"
    );

    let w = usize::try_from(props.width).expect("positive width");
    let h = usize::try_from(props.height).expect("positive height");
    let mut rgba = vec![0u8; w * h * 4];
    let mut pts: i64 = 0;
    err = [0; 512];
    // SAFETY: valid handle and RGBA buffer.
    let sw_rc = unsafe {
        bestsource_sys::bs_video_get_frame_rgba(
            guard.0,
            0,
            rgba.as_mut_ptr(),
            (props.width as isize) * 4,
            props.width,
            props.height,
            &raw mut pts,
            err.as_mut_ptr(),
            err.len(),
        )
    };
    assert_eq!(
        sw_rc,
        bestsource_sys::BS_OK,
        "SW 10-bit decode failed: {}",
        c_str_buf(&err)
    );
}
