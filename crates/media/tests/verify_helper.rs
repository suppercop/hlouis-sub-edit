//! Runs the real Windows verification helper in a child process.

use media::{
    BestSourceOptions, HybridOptions, HybridVideo, IndexStore, PreindexHandle, ProviderKind,
    UpgradeStatus, VideoProvider,
};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

fn main() {
    if media::dispatch_verify_helper().expect("helper dispatch") {
        return;
    }
    let native = std::env::var_os("HLOUIS_NATIVE_DIR").map_or_else(
        || Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.native"),
        PathBuf::from,
    );
    let ffmpeg = std::env::var_os("HLOUIS_FFMPEG")
        .map_or_else(|| native.join("tools/ffmpeg.exe"), PathBuf::from);
    if !ffmpeg.is_file() {
        assert!(
            std::env::var_os("CI").is_none(),
            "missing ffmpeg fixture tool"
        );
        return;
    }
    let dir = std::env::temp_dir().join(format!("hlouis-helper-test-{}", std::process::id()));
    std::fs::create_dir(&dir).expect("test directory");
    check_helper(&dir, &ffmpeg);
    std::fs::remove_dir_all(dir).expect("remove closed test files");
}

fn make_transport(ffmpeg: &Path, file: &Path, m2ts: bool) {
    let output = std::process::Command::new(ffmpeg)
        .args([
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=640x360:rate=30:duration=12",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=731:sample_rate=48000:duration=12",
            "-c:v",
            "mpeg2video",
            "-bf",
            "2",
            "-g",
            "12",
            "-threads",
            "1",
            "-c:a",
            "aac",
            "-f",
            "mpegts",
            "-mpegts_m2ts_mode",
            if m2ts { "1" } else { "0" },
        ])
        .arg(file)
        .output()
        .expect("generate transport stream");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn check_helper(dir: &Path, ffmpeg: &Path) {
    let store = IndexStore::new(dir.join("cache"), IndexStore::DEFAULT_MAX_BYTES);
    let cancel = AtomicBool::new(false);
    let options = HybridOptions {
        bestsource: BestSourceOptions {
            threads: 1,
            ..BestSourceOptions::default()
        },
        instant_open: true,
        index_audio: false,
        store: Some(store.clone()),
        ..HybridOptions::default()
    };
    let ts = dir.join("01.ts");
    let m2ts = dir.join("02.m2ts");
    for (path, bluray) in [(&ts, false), (&m2ts, true)] {
        make_transport(ffmpeg, path, bluray);
        let mut video =
            HybridVideo::open(path, &options, &cancel, |_, _| {}).expect("open transport stream");
        let deadline = Instant::now() + Duration::from_secs(20);
        while video.indexed_frames() < 150 {
            assert!(
                Instant::now() < deadline,
                "decoded transport prefix did not arrive"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            !video
                .poll_packet_map()
                .expect("packet safety classification")
        );
        assert_eq!(video.kind(), ProviderKind::Quick);
        let mut pixels = Vec::new();
        video
            .decode_frame_into(125, &mut pixels)
            .expect("seek into streamed prefix");
        assert!(
            video.decoded_frame_exact(125),
            "{}: streamed prefix should seek exactly",
            path.display()
        );
        assert!(matches!(video.wait_upgrade(), UpgradeStatus::Switched));
        let mut full = Vec::new();
        video
            .decode_frame_into(125, &mut full)
            .expect("seek on verified source");
        assert_eq!(pixels, full);
        drop(video);
        assert_eq!(store.entries_for(path).expect("installed index").len(), 1);
    }

    let next = dir.join("03.mts");
    std::fs::copy(&ts, &next).expect("copy sibling");
    // Give the sibling a distinct content key without changing its decoded frames.
    let mut sibling = std::fs::OpenOptions::new()
        .append(true)
        .open(&next)
        .expect("open sibling");
    sibling
        .write_all(&[0xff; 188])
        .expect("append transport padding");
    drop(sibling);
    let pre = PreindexHandle::start(&m2ts, store.clone(), 1, false).expect("start preindex");
    let deadline = Instant::now() + Duration::from_secs(20);
    while !pre.is_finished() {
        assert!(Instant::now() < deadline, "preindex did not finish");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(pre.snapshot().last_error, None);
    assert_eq!(store.entries_for(&next).expect("preindex entries").len(), 1);
    assert!(
        std::fs::read_dir(store.dir())
            .expect("index directory")
            .all(|entry| {
                !entry
                    .expect("cache entry")
                    .file_name()
                    .to_string_lossy()
                    .ends_with(".tmp")
            })
    );
    let reopened = HybridVideo::open(&next, &options, &cancel, |_, _| {}).expect("warm reopen");
    assert_eq!(reopened.kind(), ProviderKind::BestSource);
    assert!(!reopened.is_indexing());
}
