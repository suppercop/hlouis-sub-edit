//! Wave 10 Track W10-A regression tests covering:
//! - BUG-W9-2: 192-byte Blu-ray `.m2ts` with >= 400 KiB leading zeros + mid-GOP H.264 & `pcm_bluray`
//! - BUG-W9-3: Seektable-less `.flac` linear/reopen seek fallback in `bs_stream_audio_seek`
//! - BUG-W9-4: H.264 High 10 (`Hi10P`) silent software fallback on both `bs_video` and `bs_quick`
//! - P0-1: `bs_video_get_frame_planar` stride validation and 32-bit float planar decoding
//! - P0-2 / P1-1: Multi-threaded / SSE2 `ConvertHdrLut` tone-mapping without unaligned UB
//! - P0-7: Multi-video-track `bs_video_track_list` probing

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss
)]

use std::ffi::CString;
use std::os::raw::{c_char, c_int, c_void};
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
            // SAFETY: Valid `bs_video*` created by `bs_video_open_with_partial`.
            unsafe { bestsource_sys::bs_video_close(self.0) };
        }
    }
}

struct AudioGuard(*mut bestsource_sys::bs_audio);
impl Drop for AudioGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: Valid `bs_audio*` created by `bs_audio_open`.
            unsafe { bestsource_sys::bs_audio_close(self.0) };
        }
    }
}

struct StreamAudioGuard(*mut bestsource_sys::bs_stream_audio);
impl Drop for StreamAudioGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: Valid `bs_stream_audio*` created by `bs_stream_audio_open_track`.
            unsafe { bestsource_sys::bs_stream_audio_close(self.0) };
        }
    }
}

struct QuickGuard(*mut bestsource_sys::bs_quick);
impl Drop for QuickGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: Valid `bs_quick*` created by `bs_quick_open`.
            unsafe { bestsource_sys::bs_quick_close(self.0) };
        }
    }
}

fn find_ffmpeg() -> Option<PathBuf> {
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

fn c_path(path: &Path) -> CString {
    CString::new(path.to_string_lossy().as_bytes()).expect("CString path")
}

fn open_bs_video_track(
    path: &Path,
    track: c_int,
    threads: c_int,
) -> (VideoGuard, bestsource_sys::bs_video_props) {
    let cp = c_path(path);
    let mut handle: *mut bestsource_sys::bs_video = std::ptr::null_mut();
    let mut err = [0 as c_char; 512];
    // SAFETY: Valid C string path and out pointers.
    let rc = unsafe {
        bestsource_sys::bs_video_open_with_partial(
            cp.as_ptr(),
            track,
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
        "bs_video_open failed: {}",
        c_str_buf(&err)
    );
    let guard = VideoGuard(handle);
    let mut props = bestsource_sys::bs_video_props::default();
    // SAFETY: `guard.0` is an open `bs_video*`.
    unsafe { bestsource_sys::bs_video_get_props(guard.0, &raw mut props) };
    (guard, props)
}

fn strip_flac_seektable(data: &[u8]) -> Vec<u8> {
    assert!(data.starts_with(b"fLaC"), "invalid FLAC magic");
    let mut pos = 4usize;
    let mut blocks: Vec<(u8, Vec<u8>)> = Vec::new();
    let mut reached_last = false;
    while !reached_last && pos + 4 <= data.len() {
        let hdr = data[pos];
        reached_last = (hdr & 0x80) != 0;
        let btype = hdr & 0x7F;
        let len = (usize::from(data[pos + 1]) << 16)
            | (usize::from(data[pos + 2]) << 8)
            | usize::from(data[pos + 3]);
        pos += 4;
        let end = pos + len;
        assert!(end <= data.len(), "truncated FLAC metadata block");
        if btype != 3 {
            // Keep everything except SEEKTABLE (type 3).
            blocks.push((btype, data[pos..end].to_vec()));
        }
        pos = end;
    }
    assert!(!blocks.is_empty(), "FLAC must retain STREAMINFO");
    let mut out = Vec::with_capacity(data.len());
    out.extend_from_slice(b"fLaC");
    for (idx, (btype, body)) in blocks.iter().enumerate() {
        let is_last = if idx + 1 == blocks.len() { 0x80u8 } else { 0u8 };
        let len = body.len();
        out.push(is_last | btype);
        out.push(((len >> 16) & 0xFF) as u8);
        out.push(((len >> 8) & 0xFF) as u8);
        out.push((len & 0xFF) as u8);
        out.extend_from_slice(body);
    }
    out.extend_from_slice(&data[pos..]);
    out
}

fn push_exp_golomb(bits: &mut Vec<u8>, val: u32) {
    let k = val + 1;
    let bit_len = 32 - k.leading_zeros();
    let leading_zeros = bit_len - 1;
    for _ in 0..leading_zeros {
        bits.push(0);
    }
    for shift in (0..bit_len).rev() {
        bits.push(((k >> shift) & 1) as u8);
    }
}

fn push_bits(bits: &mut Vec<u8>, val: u32, count: u32) {
    for shift in (0..count).rev() {
        bits.push(((val >> shift) & 1) as u8);
    }
}

fn wrap_annexb_nal(header_byte: u8, mut rbsp_bits: Vec<u8>) -> Vec<u8> {
    rbsp_bits.push(1);
    while !rbsp_bits.len().is_multiple_of(8) {
        rbsp_bits.push(0);
    }
    let mut raw = Vec::with_capacity(1 + rbsp_bits.len() / 8);
    raw.push(header_byte);
    for chunk in rbsp_bits.as_chunks::<8>().0 {
        let mut b = 0u8;
        for (i, &bit) in chunk.iter().enumerate() {
            b |= (bit & 1) << (7 - i);
        }
        raw.push(b);
    }
    let mut out = Vec::with_capacity(raw.len() + 8);
    out.extend_from_slice(&[0, 0, 0, 1]);
    let mut zeros = 0u32;
    for byte in raw {
        if zeros == 2 && byte <= 3 {
            out.push(0x03);
            zeros = 0;
        }
        out.push(byte);
        zeros = if byte == 0 { zeros + 1 } else { 0 };
    }
    out
}

fn build_minimal_h264_hi10p_annexb() -> Vec<u8> {
    // High 10 profile (profile_idc = 110, 10-bit 4:2:0, 16x16 I_PCM IDR frame).
    let mut sps = Vec::new();
    push_bits(&mut sps, 110, 8);
    push_bits(&mut sps, 0, 8);
    push_bits(&mut sps, 30, 8);
    push_exp_golomb(&mut sps, 0);
    push_exp_golomb(&mut sps, 1); // chroma_format_idc = 1 (4:2:0)
    push_exp_golomb(&mut sps, 2); // bit_depth_luma_minus8 = 2 (10-bit)
    push_exp_golomb(&mut sps, 2); // bit_depth_chroma_minus8 = 2 (10-bit)
    push_bits(&mut sps, 0, 2);
    push_exp_golomb(&mut sps, 0);
    push_exp_golomb(&mut sps, 2);
    push_exp_golomb(&mut sps, 1);
    push_bits(&mut sps, 0, 1);
    push_exp_golomb(&mut sps, 0);
    push_exp_golomb(&mut sps, 0);
    push_bits(&mut sps, 0b1100, 4);

    let mut pps = Vec::new();
    push_exp_golomb(&mut pps, 0);
    push_exp_golomb(&mut pps, 0);
    push_bits(&mut pps, 0, 2);
    push_exp_golomb(&mut pps, 0);
    push_exp_golomb(&mut pps, 0);
    push_exp_golomb(&mut pps, 0);
    push_bits(&mut pps, 0, 3);
    push_exp_golomb(&mut pps, 0);
    push_exp_golomb(&mut pps, 0);
    push_exp_golomb(&mut pps, 0);
    push_bits(&mut pps, 0, 3);

    let mut idr = Vec::new();
    push_exp_golomb(&mut idr, 0);
    push_exp_golomb(&mut idr, 7);
    push_exp_golomb(&mut idr, 0);
    push_bits(&mut idr, 0, 4);
    push_exp_golomb(&mut idr, 0);
    push_bits(&mut idr, 0, 2);
    push_exp_golomb(&mut idr, 0);
    push_exp_golomb(&mut idr, 25); // I_PCM
    while !idr.len().is_multiple_of(8) {
        idr.push(0);
    }
    for _ in 0..384 {
        push_bits(&mut idr, 512, 10);
    }

    let mut out = wrap_annexb_nal(0x67, sps);
    out.extend_from_slice(&wrap_annexb_nal(0x68, pps));
    out.extend_from_slice(&wrap_annexb_nal(0x65, idr));
    out
}

fn synthesize_leading_zeros_midgop_m2ts(dir: &Path, ffmpeg: &Path) -> PathBuf {
    let raw_m2ts = dir.join("raw.m2ts");
    let broken_m2ts = dir.join("leading_zeros_midgop.m2ts");
    let status = Command::new(ffmpeg)
        .args([
            "-y",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=128x72:rate=24:duration=2",
            "-f",
            "lavfi",
            "-i",
            "sine=f=440:r=48000:d=2",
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
        .expect("run ffmpeg m2ts");
    assert!(status.success(), "ffmpeg failed synthesizing 192-byte M2TS");

    let raw = std::fs::read(&raw_m2ts).expect("read raw m2ts");
    assert_eq!(raw.len() % 192, 0, "expected 192-byte M2TS packets");

    // Prepend 450 KiB of leading zeros and strip the first GOP's IDR/SPS/PPS packets (`<= 16`)
    // so decoding hits mid-GOP P frames + malformed payload before recovering on the 2nd IDR.
    let mut modified = vec![0u8; 450 * 1024];
    let mut video_seen = 0usize;
    let mut audio_seen = 0usize;
    for pkt in raw.as_chunks::<192>().0 {
        assert_eq!(pkt[4], 0x47, "missing TS sync byte in 192-byte packet");
        let pid = (u16::from(pkt[5] & 0x1F) << 8) | u16::from(pkt[6]);
        if pid == 0x1011 {
            video_seen += 1;
            if video_seen <= 16 {
                continue;
            }
            if video_seen <= 18 {
                let mut corrupted = pkt.to_vec();
                corrupted[16..].fill(0xAA);
                modified.extend_from_slice(&corrupted);
                continue;
            }
        } else if pid == 0x1100 {
            audio_seen += 1;
            if audio_seen == 1 {
                let mut corrupted = pkt.to_vec();
                corrupted[18..].fill(0x55);
                modified.extend_from_slice(&corrupted);
                continue;
            }
        }
        modified.extend_from_slice(pkt);
    }
    std::fs::write(&broken_m2ts, &modified).expect("write leading_zeros_midgop.m2ts");
    broken_m2ts
}

#[test]
fn m2ts_leading_zeros_and_midgop_h264_pcm_bluray_indexes_cleanly() {
    let Some(ffmpeg) = find_ffmpeg() else {
        return;
    };
    let scratch = TempScratch::new("bs_w10_m2ts");
    let broken_m2ts = synthesize_leading_zeros_midgop_m2ts(&scratch.dir, &ffmpeg);

    let cp = c_path(&broken_m2ts);
    let mut vtracks = vec![bestsource_sys::bs_video_track_info::default(); 8];
    let mut err = [0 as c_char; 512];
    // SAFETY: Valid C path and slice buffer.
    let vcount = unsafe {
        bestsource_sys::bs_video_track_list(
            cp.as_ptr(),
            vtracks.as_mut_ptr(),
            vtracks.len() as c_int,
            err.as_mut_ptr(),
            err.len(),
        )
    };
    assert!(
        vcount >= 1,
        "bs_video_track_list failed on 450 KiB leading-zero M2TS: count={vcount}, err={}",
        c_str_buf(&err)
    );
    assert!(vtracks[0].width == 128 && vtracks[0].height == 72);

    let mut atracks = vec![bestsource_sys::bs_audio_track_info::default(); 8];
    err = [0; 512];
    // SAFETY: Valid C path and slice buffer.
    let acount = unsafe {
        bestsource_sys::bs_audio_track_list(
            cp.as_ptr(),
            atracks.as_mut_ptr(),
            atracks.len() as c_int,
            err.as_mut_ptr(),
            err.len(),
        )
    };
    assert!(
        acount >= 1,
        "bs_audio_track_list failed on 450 KiB leading-zero M2TS: count={acount}, err={}",
        c_str_buf(&err)
    );

    let (vguard, vprops) = open_bs_video_track(&broken_m2ts, -1, 1);
    assert!(
        vprops.num_frames >= 12,
        "expected >= 12 indexed video frames past mid-GOP error, got {}",
        vprops.num_frames
    );
    let mut rgba = vec![0u8; (vprops.width * vprops.height * 4) as usize];
    let mut vpts = 0i64;
    err = [0; 512];
    // SAFETY: `vguard.0` is valid and `rgba` fits `width * height * 4` bytes.
    let frc = unsafe {
        bestsource_sys::bs_video_get_frame_rgba_opt(
            vguard.0,
            0,
            rgba.as_mut_ptr(),
            (vprops.width as isize) * 4,
            vprops.width,
            vprops.height,
            0,
            &raw mut vpts,
            err.as_mut_ptr(),
            err.len(),
        )
    };
    assert_eq!(
        frc,
        bestsource_sys::BS_OK,
        "m2ts frame decode failed: {}",
        c_str_buf(&err)
    );

    let mut ahandle: *mut bestsource_sys::bs_audio = std::ptr::null_mut();
    err = [0; 512];
    // SAFETY: Valid C path and out pointers.
    let arc = unsafe {
        bestsource_sys::bs_audio_open(
            cp.as_ptr(),
            -1,
            1,
            bestsource_sys::BS_CACHE_DISABLE,
            std::ptr::null(),
            None,
            std::ptr::null_mut(),
            &raw mut ahandle,
            err.as_mut_ptr(),
            err.len(),
        )
    };
    assert_eq!(
        arc,
        bestsource_sys::BS_OK,
        "bs_audio_open failed on pcm_bluray M2TS: {}",
        c_str_buf(&err)
    );
    let aguard = AudioGuard(ahandle);
    let mut aprops = bestsource_sys::bs_audio_props::default();
    // SAFETY: Open `bs_audio*`.
    unsafe { bestsource_sys::bs_audio_get_props(aguard.0, &raw mut aprops) };
    assert!(
        aprops.num_samples > 24_000,
        "expected valid pcm_bluray samples, got {}",
        aprops.num_samples
    );
}

fn verify_flac_stream_seek(
    stream: *mut bestsource_sys::bs_stream_audio,
    ref_audio: *mut bestsource_sys::bs_audio,
    stride: usize,
    target: i64,
) {
    let mut err = [0 as c_char; 512];
    // SAFETY: Valid `bs_stream_audio*`.
    let seek_rc = unsafe {
        bestsource_sys::bs_stream_audio_seek(stream, target, err.as_mut_ptr(), err.len())
    };
    assert_eq!(
        seek_rc,
        bestsource_sys::BS_OK,
        "bs_stream_audio_seek({target}) failed on seektable-less FLAC: {}",
        c_str_buf(&err)
    );
    let frames = 1024usize;
    let mut got = vec![0u8; frames * stride];
    let mut written = 0usize;
    err = [0; 512];
    // SAFETY: Valid `bs_stream_audio*` and slice buffer.
    let read_rc = unsafe {
        bestsource_sys::bs_stream_audio_read(
            stream,
            got.as_mut_ptr(),
            frames,
            &raw mut written,
            err.as_mut_ptr(),
            err.len(),
        )
    };
    assert_eq!(
        read_rc,
        bestsource_sys::BS_OK,
        "read err: {}",
        c_str_buf(&err)
    );
    assert_eq!(written, frames);

    let mut expected = vec![0u8; frames * stride];
    err = [0; 512];
    // SAFETY: Valid `bs_audio*` and slice buffer.
    let p_rc = unsafe {
        bestsource_sys::bs_audio_get_packed(
            ref_audio,
            expected.as_mut_ptr(),
            target,
            frames as i64,
            err.as_mut_ptr(),
            err.len(),
        )
    };
    assert_eq!(
        p_rc,
        bestsource_sys::BS_OK,
        "packed err: {}",
        c_str_buf(&err)
    );
    assert_eq!(
        got, expected,
        "seeked samples at {target} on seektable-less FLAC must match BestAudioSource exactly"
    );
}

#[test]
fn seektableless_flac_stream_audio_seeks_and_reads_accurately() {
    let Some(ffmpeg) = find_ffmpeg() else {
        return;
    };
    let scratch = TempScratch::new("bs_w10_flac");
    let raw_flac = scratch.dir.join("with_table.flac");
    let no_table_flac = scratch.dir.join("no_seektable.flac");

    let status = Command::new(&ffmpeg)
        .args([
            "-y",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "sine=f=440:r=48000:d=2",
            "-ac",
            "2",
            "-c:a",
            "flac",
        ])
        .arg(&raw_flac)
        .status()
        .expect("run ffmpeg flac");
    assert!(status.success(), "ffmpeg failed creating FLAC");

    let raw_bytes = std::fs::read(&raw_flac).expect("read raw flac");
    let stripped = strip_flac_seektable(&raw_bytes);
    std::fs::write(&no_table_flac, &stripped).expect("write seektableless flac");

    let cp = c_path(&no_table_flac);

    // Ground truth decoded via BestAudioSource (`bs_audio_open`).
    let mut bs_aud: *mut bestsource_sys::bs_audio = std::ptr::null_mut();
    let mut err = [0 as c_char; 512];
    // SAFETY: Valid C path and out pointers.
    let rc_ref = unsafe {
        bestsource_sys::bs_audio_open(
            cp.as_ptr(),
            -1,
            1,
            bestsource_sys::BS_CACHE_DISABLE,
            std::ptr::null(),
            None,
            std::ptr::null_mut(),
            &raw mut bs_aud,
            err.as_mut_ptr(),
            err.len(),
        )
    };
    assert_eq!(
        rc_ref,
        bestsource_sys::BS_OK,
        "bs_audio_open failed: {}",
        c_str_buf(&err)
    );
    let ref_guard = AudioGuard(bs_aud);
    let mut ref_props = bestsource_sys::bs_audio_props::default();
    // SAFETY: Open `bs_audio*`.
    unsafe { bestsource_sys::bs_audio_get_props(ref_guard.0, &raw mut ref_props) };
    let stride = (ref_props.channels as usize) * (ref_props.bytes_per_sample as usize);

    // Open streaming audio directly on seektable-less FLAC.
    let mut stream: *mut bestsource_sys::bs_stream_audio = std::ptr::null_mut();
    let mut st_props = bestsource_sys::bs_audio_props::default();
    err = [0; 512];
    // SAFETY: Valid C path and out pointers.
    let s_rc = unsafe {
        bestsource_sys::bs_stream_audio_open_track(
            cp.as_ptr(),
            -1,
            &raw mut stream,
            &raw mut st_props,
            err.as_mut_ptr(),
            err.len(),
        )
    };
    assert_eq!(
        s_rc,
        bestsource_sys::BS_OK,
        "bs_stream_audio_open_track failed: {}",
        c_str_buf(&err)
    );
    let stream_guard = StreamAudioGuard(stream);

    for target in [48_000_i64, 72_000_i64, 12_000_i64] {
        verify_flac_stream_seek(stream_guard.0, ref_guard.0, stride, target);
    }
}

#[test]
fn h264_hi10p_reports_unsupported_hw_codec_silently_on_video_and_quick() {
    let Some(ffmpeg) = find_ffmpeg() else {
        return;
    };
    let scratch = TempScratch::new("bs_w10_hi10p");
    let annexb = scratch.dir.join("hi10p.h264");
    let mkv = scratch.dir.join("hi10p.mkv");
    std::fs::write(&annexb, build_minimal_h264_hi10p_annexb()).expect("write annexb");

    let status = Command::new(&ffmpeg)
        .args(["-y", "-v", "error", "-r", "24", "-i"])
        .arg(&annexb)
        .args(["-c:v", "copy"])
        .arg(&mkv)
        .status()
        .expect("mux hi10p mkv");
    assert!(status.success(), "ffmpeg failed wrapping H.264 Hi10P MKV");

    let (vguard, props) = open_bs_video_track(&mkv, -1, 1);
    assert_eq!(props.bits, 10);
    let mut df = bestsource_sys::bs_display_frame::default();
    let mut err = [0 as c_char; 512];
    // SAFETY: Open `bs_video*`.
    let d3d_rc = unsafe {
        bestsource_sys::bs_video_get_frame_d3d11(
            vguard.0,
            0,
            0,
            &raw mut df,
            err.as_mut_ptr(),
            err.len(),
        )
    };
    assert_ne!(d3d_rc, bestsource_sys::BS_OK);
    let vmsg = c_str_buf(&err);
    assert!(
        vmsg.contains("codec profile does not support device type d3d11va"),
        "expected silent codec-profile unsupported error on bs_video, got: {vmsg}"
    );

    // Quick provider must also reject Hi10P upfront with exact silent unsupported classification.
    let cp = c_path(&mkv);
    let mut qptr: *mut bestsource_sys::bs_quick = std::ptr::null_mut();
    err = [0; 512];
    // SAFETY: Valid C path and out pointer.
    let q_open = unsafe {
        bestsource_sys::bs_quick_open(
            cp.as_ptr(),
            -1,
            1,
            &raw mut qptr,
            err.as_mut_ptr(),
            err.len(),
        )
    };
    assert_eq!(
        q_open,
        bestsource_sys::BS_OK,
        "quick open err: {}",
        c_str_buf(&err)
    );
    let qguard = QuickGuard(qptr);
    err = [0; 512];
    // SAFETY: Open `bs_quick*`.
    let q_d3d = unsafe {
        bestsource_sys::bs_quick_get_frame_d3d11(
            qguard.0,
            0,
            &raw mut df,
            err.as_mut_ptr(),
            err.len(),
        )
    };
    assert_ne!(q_d3d, bestsource_sys::BS_OK);
    let qmsg = c_str_buf(&err);
    assert!(
        qmsg.contains("codec profile does not support device type d3d11va"),
        "expected silent codec-profile unsupported error on bs_quick, got: {qmsg}"
    );
}

#[test]
fn planar_get_frame_rejects_undersized_stride_and_supports_32bit_float() {
    let Some(ffmpeg) = find_ffmpeg() else {
        return;
    };
    let scratch = TempScratch::new("bs_w10_planar32");
    let nut = scratch.dir.join("float32.nut");
    let status = Command::new(&ffmpeg)
        .args([
            "-y",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=c=red:s=32x16:r=24:d=0.2",
            "-c:v",
            "rawvideo",
            "-pix_fmt",
            "gbrpf32le",
            "-f",
            "nut",
        ])
        .arg(&nut)
        .status()
        .expect("create 32-bit float nut");
    assert!(status.success(), "ffmpeg failed creating gbrpf32le NUT");

    let (vguard, props) = open_bs_video_track(&nut, -1, 1);
    assert_eq!(props.bits, 32);
    assert_eq!(props.width, 32);
    assert_eq!(props.height, 16);

    // Undersized stride (2 bytes/sample instead of 4) must be rejected safely before writing planes.
    let mut small = vec![0u8; 32 * 16 * 2];
    let dst_small = [small.as_mut_ptr(), small.as_mut_ptr(), small.as_mut_ptr()];
    let bad_strides = [64isize, 64, 64];
    let mut err = [0 as c_char; 512];
    // SAFETY: Open `bs_video*`; C++ guard checks strides against `bits` before touching pointers.
    let rc_bad = unsafe {
        bestsource_sys::bs_video_get_frame_planar(
            vguard.0,
            0,
            dst_small.as_ptr(),
            bad_strides.as_ptr(),
            err.as_mut_ptr(),
            err.len(),
        )
    };
    assert_ne!(
        rc_bad,
        bestsource_sys::BS_OK,
        "undersized 32-bit stride must fail"
    );
    assert!(
        c_str_buf(&err).contains("stride"),
        "unexpected error: {}",
        c_str_buf(&err)
    );

    // Properly sized 4-byte/sample buffers succeed cleanly without overflow.
    let stride = 32usize * 4;
    let mut p0 = vec![0u8; stride * 16];
    let mut p1 = vec![0u8; stride * 16];
    let mut p2 = vec![0u8; stride * 16];
    let dst_ok = [p0.as_mut_ptr(), p1.as_mut_ptr(), p2.as_mut_ptr()];
    let ok_strides = [stride as isize; 3];
    err = [0; 512];
    // SAFETY: Each plane buffer holds `32 * 16 * 4` bytes matching `ok_strides`.
    let rc_ok = unsafe {
        bestsource_sys::bs_video_get_frame_planar(
            vguard.0,
            0,
            dst_ok.as_ptr(),
            ok_strides.as_ptr(),
            err.as_mut_ptr(),
            err.len(),
        )
    };
    assert_eq!(
        rc_ok,
        bestsource_sys::BS_OK,
        "planar 32-bit decode err: {}",
        c_str_buf(&err)
    );
}

#[test]
fn hdr_lut_tone_mapping_produces_valid_rgba_across_multithread_path() {
    let Some(ffmpeg) = find_ffmpeg() else {
        return;
    };
    let scratch = TempScratch::new("bs_w10_hdrlut");
    let mkv = scratch.dir.join("hdr10_pq.mkv");
    // Size 384x200 = 76,800 pixels > 65,536 so ConvertHdrLut exercises multi-threaded SIMD rows.
    let status = Command::new(&ffmpeg)
        .args([
            "-y",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=384x200:rate=24:duration=0.2",
            "-c:v",
            "ffv1",
            "-pix_fmt",
            "yuv420p10le",
            "-color_primaries",
            "bt2020",
            "-color_trc",
            "smpte2084",
            "-colorspace",
            "bt2020nc",
        ])
        .arg(&mkv)
        .status()
        .expect("create hdr mkv");
    assert!(status.success(), "ffmpeg failed creating HDR test clip");

    let (vguard, props) = open_bs_video_track(&mkv, -1, 1);
    let w = props.width as usize;
    let h = props.height as usize;
    let mut rgba = vec![0u8; w * h * 4];
    let mut pts = 0i64;
    let mut err = [0 as c_char; 512];
    // SAFETY: `rgba` holds `w * h * 4` bytes.
    let rc = unsafe {
        bestsource_sys::bs_video_get_frame_rgba_opt(
            vguard.0,
            0,
            rgba.as_mut_ptr(),
            (w * 4) as isize,
            props.width,
            props.height,
            1,
            &raw mut pts,
            err.as_mut_ptr(),
            err.len(),
        )
    };
    assert_eq!(
        rc,
        bestsource_sys::BS_OK,
        "ConvertHdrLut failed: {}",
        c_str_buf(&err)
    );
    assert!(rgba.as_chunks::<4>().0.iter().all(|px| px[3] == 255));
    assert!(
        rgba.as_chunks::<4>()
            .0
            .iter()
            .any(|px| px[0] > 40 || px[1] > 40 || px[2] > 40)
    );
}

unsafe extern "C" fn count_video_packets_cb(
    user: *mut c_void,
    _pts: i64,
    _dts: i64,
    _pos: i64,
    key: c_int,
) -> c_int {
    if !user.is_null() && key >= 0 {
        // SAFETY: Points to local `usize` on stack for synchronous `bs_scan_packets` call.
        unsafe { *user.cast::<usize>() += 1 };
    }
    0
}

#[test]
fn multi_video_track_list_probes_all_video_tracks() {
    let Some(ffmpeg) = find_ffmpeg() else {
        return;
    };
    let scratch = TempScratch::new("bs_w10_multivid");
    let mkv = scratch.dir.join("two_video.mkv");
    let status = Command::new(&ffmpeg)
        .args([
            "-y",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=128x72:rate=24:duration=0.2",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=64x48:rate=24:duration=0.2",
            "-map",
            "0:v:0",
            "-map",
            "1:v:0",
            "-c:v:0",
            "ffv1",
            "-c:v:1",
            "ffv1",
        ])
        .arg(&mkv)
        .status()
        .expect("create multi-video mkv");
    assert!(status.success(), "ffmpeg failed creating 2-video MKV");

    let cp = c_path(&mkv);
    let mut list = vec![bestsource_sys::bs_video_track_info::default(); 4];
    let mut err = [0 as c_char; 512];
    // SAFETY: Valid C path and slice buffer.
    let count = unsafe {
        bestsource_sys::bs_video_track_list(
            cp.as_ptr(),
            list.as_mut_ptr(),
            list.len() as c_int,
            err.as_mut_ptr(),
            err.len(),
        )
    };
    assert_eq!(count, 2, "expected 2 video tracks: {}", c_str_buf(&err));
    assert_eq!((list[0].width, list[0].height), (128, 72));
    assert_eq!((list[1].width, list[1].height), (64, 48));

    let (_v2, props2) = open_bs_video_track(&mkv, -2, 1);
    assert_eq!((props2.width, props2.height), (64, 48));

    // Exercise ProbeStreamInfo hook path through `bs_scan_packets` on track 1 as well.
    let mut pkts = 0usize;
    let (mut tnum, mut tden, mut dur, mut trusted) = (0, 0, 0i64, 0);
    err = [0; 512];
    // SAFETY: Valid pointers and synchronous callback.
    let scan_rc = unsafe {
        bestsource_sys::bs_scan_packets(
            cp.as_ptr(),
            1,
            count_video_packets_cb,
            (&raw mut pkts).cast(),
            &raw mut tnum,
            &raw mut tden,
            &raw mut dur,
            &raw mut trusted,
            err.as_mut_ptr(),
            err.len(),
        )
    };
    assert_eq!(
        scan_rc,
        bestsource_sys::BS_OK,
        "bs_scan_packets failed: {}",
        c_str_buf(&err)
    );
    assert!(pkts >= 1);
}

fn build_9mib_gap_m2ts(dir: &Path, ffmpeg: &Path) -> PathBuf {
    let raw_m2ts = dir.join("raw_9mib_src.m2ts");
    let gapped_m2ts = dir.join("damaged_9mib_gap.m2ts");
    let status = Command::new(ffmpeg)
        .args([
            "-y",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=128x72:rate=24:duration=2",
            "-f",
            "lavfi",
            "-i",
            "sine=f=440:r=48000:d=2",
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
        .expect("run ffmpeg m2ts");
    assert!(status.success(), "ffmpeg failed synthesizing 9MiB-gap M2TS");

    let raw = std::fs::read(&raw_m2ts).expect("read raw m2ts");
    assert_eq!(raw.len() % 192, 0, "expected 192-byte M2TS packets");
    let pkts = raw.as_chunks::<192>().0;
    let split_idx = pkts.len() / 2;

    // 400 KiB leading zero gap + first half + 9 MiB mid-stream zero gap (> 4 MiB, < 64 MiB)
    // + 1 corrupted packet at gap exit + second half of packets.
    let mut modified = Vec::with_capacity(400 * 1024 + 9 * 1024 * 1024 + raw.len());
    modified.resize(400 * 1024, 0);
    for pkt in &pkts[..split_idx] {
        modified.extend_from_slice(pkt);
    }
    modified.resize(modified.len() + 9 * 1024 * 1024, 0);
    let mut corrupted_after_gap = false;
    for pkt in &pkts[split_idx..] {
        let pid = (u16::from(pkt[5] & 0x1F) << 8) | u16::from(pkt[6]);
        if !corrupted_after_gap && pid == 0x1011 {
            corrupted_after_gap = true;
            let mut bad = *pkt;
            bad[16..].fill(0xAA);
            modified.extend_from_slice(&bad);
            continue;
        }
        modified.extend_from_slice(pkt);
    }
    std::fs::write(&gapped_m2ts, &modified).expect("write damaged_9mib_gap.m2ts");
    gapped_m2ts
}

fn verify_m2ts_pcm_bluray_stream(cp: &CString, file_path: &Path) {
    let mut atracks = vec![bestsource_sys::bs_audio_track_info::default(); 8];
    let mut err = [0 as c_char; 512];
    // SAFETY: Valid C path and slice buffer.
    let acount = unsafe {
        bestsource_sys::bs_audio_track_list(
            cp.as_ptr(),
            atracks.as_mut_ptr(),
            atracks.len() as c_int,
            err.as_mut_ptr(),
            err.len(),
        )
    };
    assert!(
        acount >= 1,
        "bs_audio_track_list failed on 9 MiB gap M2TS: {}",
        c_str_buf(&err)
    );
    assert_eq!(atracks[0].channels, 2);
    assert_eq!(atracks[0].sample_rate, 48_000);

    let mut stream: *mut bestsource_sys::bs_stream_audio = std::ptr::null_mut();
    let mut sprops = bestsource_sys::bs_audio_props::default();
    err = [0; 512];
    // SAFETY: Valid C path and out pointers.
    let s_rc = unsafe {
        bestsource_sys::bs_stream_audio_open_track(
            cp.as_ptr(),
            -1,
            &raw mut stream,
            &raw mut sprops,
            err.as_mut_ptr(),
            err.len(),
        )
    };
    assert_eq!(
        s_rc,
        bestsource_sys::BS_OK,
        "bs_stream_audio_open_track failed on 9 MiB gap M2TS: {}",
        c_str_buf(&err)
    );
    let stream_guard = StreamAudioGuard(stream);
    err = [0; 512];
    // SAFETY: Valid `bs_stream_audio*`.
    let seek_rc = unsafe {
        bestsource_sys::bs_stream_audio_seek(stream_guard.0, 60_000, err.as_mut_ptr(), err.len())
    };
    assert_eq!(
        seek_rc,
        bestsource_sys::BS_OK,
        "bs_stream_audio_seek across 9 MiB gap failed: {}",
        c_str_buf(&err)
    );
    let frames = 2048usize;
    let stride = (sprops.channels as usize) * (sprops.bytes_per_sample as usize);
    let mut pcm = vec![0u8; frames * stride];
    let mut written = 0usize;
    err = [0; 512];
    // SAFETY: Valid `bs_stream_audio*` and buffer.
    let read_rc = unsafe {
        bestsource_sys::bs_stream_audio_read(
            stream_guard.0,
            pcm.as_mut_ptr(),
            frames,
            &raw mut written,
            err.as_mut_ptr(),
            err.len(),
        )
    };
    assert_eq!(
        read_rc,
        bestsource_sys::BS_OK,
        "bs_stream_audio_read failed: {}",
        c_str_buf(&err)
    );
    assert!(written > 0, "expected decoded pcm_bluray samples past gap");
    assert!(
        pcm[..written * stride].iter().any(|&b| b != 0),
        "pcm_bluray audio past 9 MiB gap must not be silent"
    );

    let mut ahandle: *mut bestsource_sys::bs_audio = std::ptr::null_mut();
    err = [0; 512];
    // SAFETY: Valid C path and out pointers.
    let a_rc = unsafe {
        bestsource_sys::bs_audio_open(
            cp.as_ptr(),
            -1,
            1,
            bestsource_sys::BS_CACHE_DISABLE,
            std::ptr::null(),
            None,
            std::ptr::null_mut(),
            &raw mut ahandle,
            err.as_mut_ptr(),
            err.len(),
        )
    };
    assert_eq!(
        a_rc,
        bestsource_sys::BS_OK,
        "bs_audio_open failed on {}: {}",
        file_path.display(),
        c_str_buf(&err)
    );
    let _aguard = AudioGuard(ahandle);
}

#[test]
fn m2ts_large_midstream_zero_gap_recovers_packets_video_and_pcm_bluray() {
    let Some(ffmpeg) = find_ffmpeg() else {
        return;
    };
    let scratch = TempScratch::new("bs_w10_m2ts_9mib");
    let gapped = build_9mib_gap_m2ts(&scratch.dir, &ffmpeg);
    let cp = c_path(&gapped);

    let mut vtracks = vec![bestsource_sys::bs_video_track_info::default(); 8];
    let mut err = [0 as c_char; 512];
    // SAFETY: Valid C path and slice buffer.
    let vcount = unsafe {
        bestsource_sys::bs_video_track_list(
            cp.as_ptr(),
            vtracks.as_mut_ptr(),
            vtracks.len() as c_int,
            err.as_mut_ptr(),
            err.len(),
        )
    };
    assert!(
        vcount >= 1,
        "bs_video_track_list failed: {}",
        c_str_buf(&err)
    );

    let mut scanned = 0usize;
    let (mut tnum, mut tden, mut dur, mut trusted) = (0, 0, 0i64, 0);
    err = [0; 512];
    // SAFETY: Valid pointers and synchronous callback.
    let scan_rc = unsafe {
        bestsource_sys::bs_scan_packets(
            cp.as_ptr(),
            vtracks[0].stream_index,
            count_video_packets_cb,
            (&raw mut scanned).cast(),
            &raw mut tnum,
            &raw mut tden,
            &raw mut dur,
            &raw mut trusted,
            err.as_mut_ptr(),
            err.len(),
        )
    };
    assert_eq!(
        scan_rc,
        bestsource_sys::BS_OK,
        "bs_scan_packets failed on 9 MiB gap M2TS: {}",
        c_str_buf(&err)
    );
    assert!(
        scanned >= 36,
        "expected >= 36 scanned video packets across 9 MiB gap, got {scanned}"
    );

    let (vguard, vprops) = open_bs_video_track(&gapped, -1, 1);
    assert!(
        vprops.num_frames >= 36,
        "expected >= 36 video frames past 9 MiB gap, got {}",
        vprops.num_frames
    );
    let mut rgba = vec![0u8; (vprops.width * vprops.height * 4) as usize];
    let mut vpts = 0i64;
    for target_frame in [0i64, vprops.num_frames - 1] {
        err = [0; 512];
        // SAFETY: `vguard.0` is valid and `rgba` fits `width * height * 4` bytes.
        let frc = unsafe {
            bestsource_sys::bs_video_get_frame_rgba_opt(
                vguard.0,
                target_frame,
                rgba.as_mut_ptr(),
                (vprops.width as isize) * 4,
                vprops.width,
                vprops.height,
                0,
                &raw mut vpts,
                err.as_mut_ptr(),
                err.len(),
            )
        };
        assert_eq!(
            frc,
            bestsource_sys::BS_OK,
            "decode failed at frame {target_frame}: {}",
            c_str_buf(&err)
        );
    }

    verify_m2ts_pcm_bluray_stream(&cp, &gapped);
}
