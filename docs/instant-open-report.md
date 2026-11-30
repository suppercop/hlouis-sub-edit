# Windows instant video open

## Design

- The native editor opens its quick video decoder and its linear PCM stream independently. The audio decoder fills the existing PCM cache and waveform pyramid in order. The spectrum uses the decoded PCM available for the viewport. The first decoded audio timestamp supplies the initial padding or preroll trim on the same container timeline as video.
- A demux-only pass reads video packet PTS, DTS, byte positions and keyframe flags. It sorts the records by presentation timestamp and installs the timing and seek anchors on the open quick decoder. The packet map is usable for progressive H.264, HEVC, AV1 and VP9 in MKV/MP4-family containers with unique, present timestamps and no discarded or corrupt packets. The fallback uses sequential decode ordinals and the demuxer's seek points.
- The desktop executable launches a copy of itself in a private verification mode. The helper enters Windows process background mode before opening FFmpeg and requests EcoQoS for the whole process. The helper relaxes only its hard working-set ceiling when Windows background mode set one. The process keeps its background CPU and I/O priorities. A pipe conveys recent playback, scrubbing and scroll activity. The decode callback sleeps briefly after foreground activity within 250 ms. The worker kills and reaps the helper on cancellation. Closing the video drops the provider and signals the shared cancellation token.
- Both passes expose a pure Rust presentation map in `keyframes`. The verified BestSource decoder replaces the quick decoder on the worker. The worker maps the displayed PTS to the verified frame, keeps the existing image visible, and publishes timing and frame number together. Frame renumbering produces one localized notice. The existing Aegisub frame-boundary conversions and BestSource RFF setting apply. Subtitle event times are untouched.
- The verified video index uses the file size, modification time and three 64 KiB samples (start, middle and end). Native verification writes into a unique sibling `.tmp` directory. The parent validates that index and the source fingerprint before atomically renaming the closed index to its final path. A completed index is reused after moving or renaming a file with the same fingerprint.

## What is approximate

Before the packet map arrives, frames decoded in sequence from frame zero have exact ordinals. A jump outside that range shows the preceding accessible seek point and marks the frame readout with `~`. Frame commands and timing snaps on that view are blocked. Eligible packet timing is usable as soon as it is installed, and a seek uses the actual decoded PTS to confirm the target. MPEG transport streams, VOB and other untrusted sources stay on the quick preview until verification. The audio waveform and spectrum grow as the sequential PCM cache fills. Audio scrubbing can use decoded ranges immediately.

## Where indexing time goes

Measured with the pinned FFmpeg on the owner files using Windows-managed file caching. The demux row reads the whole file in one pass. Decode and checksum rows stop after 1,000 video frames. The checksum pair uses the same planar format on both paths and D3D11VA includes `hwdownload`. The difference between software decode and software checksum includes FFmpeg's raw output and checksum costs, so it is an estimate of incremental hashing overhead. These are FFmpeg wall times and use a different hash from BestSource's XXH3.

| Video | Full demux | Software decode, 1,000 frames | Software checksum | D3D11VA checksum | Differing checksum rows |
| --- | ---: | ---: | ---: | ---: | ---: |
| Look Back, 4K HEVC Main 10 | 15.09 s | 5.57 s | 7.19 s | 11.04 s | 0 of 1,000 |
| Fool Night E01, AV1 Main 10 | 1.28 s | 1.57 s | 2.00 s | 4.34 s | 0 of 1,000 |
| TANK.CHAIR E08, H.264 | Not timed | Not timed | 1.91 s | 2.71 s | 0 of 1,000 |

The packet pass is a small part of the reported Look Back wait. At 5.57 seconds per 1,000 frames, software decode alone is on the scale of minutes for a feature-length 4K video. The checksum trial adds 1.62 seconds per 1,000 frames. A separate read-only sequential pass read 11.55 GB in 8.89 s (Look Back), 1.02 GB in 0.99 s (TANK.CHAIR), and 773 MB in 0.63 s (Fool Night). These are filesystem read times with Windows-managed caching. A second 1,000-frame checksum pair used four threads on both sides. Software and D3D11VA took 12.93 and 13.63 s on Look Back, 3.31 and 5.97 s on Fool Night, and 2.29 and 2.77 s on TANK.CHAIR. All checksum rows matched again. The verifier uses software and the existing BestSource hashing path. The verified preview can still use Sol-2 D3D11VA.

## Editor timings

The paired measurements ran on the owner PC on November 30, 2026, with the i7-1260P and Intel Iris Xe. The release egui harness used 20,000 subtitle rows. It samples the CPU-side egui frame at 60 Hz and plays five seconds once it has the first nonzero PCM and presented frame. The first advancing WASAPI clock is an output-device observation. The UI percentiles cover the time with video-index progress shown, including the five-second playback interval where it overlaps. Windows managed file caching.

| Video | Before first audio | Before first video | Before full index | Before UI p50 / p99 | After first PCM / advancing WASAPI | After first video | After packet map | After full index | After UI p50 / p99 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Look Back | 81.866 s PCM / 81.919 s WASAPI | 0.164 s | 605.261 s | 1.142 / 5.489 ms | 0.710 / 0.745 s | 0.144 s | 16.779 s | 1,377.238 s | 0.622 / 1.361 ms |
| TANK.CHAIR | 8.338 s PCM / 8.391 s WASAPI | 0.106 s | 37.888 s | 1.056 / 11.937 ms | 0.554 / 0.613 s | 0.106 s | 1.218 s | 151.997 s | 0.513 / 5.430 ms |
| Fool Night E01 | 17.072 s PCM / 17.130 s WASAPI | 0.105 s | 67.638 s | 0.986 / 7.993 ms | 0.512 / 0.571 s | 0.089 s | 1.356 s | 190.140 s | 0.523 / 3.801 ms |

Each pair used fresh BestSource caches. There was no compiler overlap at the five-second checks. The Look Back rerun used the eight-thread helper. TANK.CHAIR and Fool Night used the four-thread helper and were measured before the deferred-play and external-timing preservation changes. The harness requests playback after PCM is available.

| Warm cache reopen | Verified timing | First video | First PCM | Advancing WASAPI clock |
| --- | ---: | ---: | ---: | ---: |
| Look Back | 42 ms | 245 ms | 668 ms | 703 ms |
| TANK.CHAIR | 44 ms | 122 ms | 500 ms | 560 ms |
| Fool Night E01 | 44 ms | 89 ms | 510 ms | 567 ms |

All three warm runs loaded existing verified timing without starting a new index. The repository's historical Aegisub 3.5.1 cached-open reference is 3.34 s. These runs use the editor harness on the named files. [Aegisub baseline](aegisub-baseline.md)

Full verification took longer than the old in-process scan on every file. The packet map made frame timing available 588.48 s earlier on Look Back, 36.67 s earlier on TANK.CHAIR, and 66.28 s earlier on Fool Night.

The initial full TANK.CHAIR trial overlapped builds and included an exploratory helper-only memory-priority adjustment. Its warm reopen used the verified cache and reached first video in 550 ms. A follow-up on a 12-second trim measured the same isolated software pass with four, eight, and 14 decoder threads at 2.205, 2.366, and 2.775 s. The production helper keeps the four-thread cap for sources up to 1080p.

A paired startup diagnostic under active builds moved Look Back from 142.17 s to first PCM (142.20 s to WASAPI clock advance) down to 1.015 s (1.050 s to clock advance). Its first video frame moved from 487 ms to 265 ms. The packet map arrived at 25.95 s in that run.

A four-thread Look Back trial reached 1.49 GB of source reads at 294 s into verification. I stopped that trial to tune the 4K cap. On a read-only-derived 30-second 4K sample, the isolated verifier took 14.175 s at four threads, 8.688 s at eight, and 7.073 s at twelve. The production helper uses up to eight for sources above 1080p to keep decoder concurrency within the laptop's eight E-cores. The helper requests EcoQoS. Core placement still needs a scheduler trace.

A 12-second TANK.CHAIR trim verified through the helper in 6.557 s with 5.483 / 9.162 ms UI p50 / p99 while exercising playback. Its first PCM and first video arrived in 215 and 238 ms. The same test file, renamed after closing, reopened from the verified cache with first PCM in 194 ms and first video in 199 ms.

The release build with the working-set adjustment verified the same 12-second trim in 1.807 s. An existing verified cache for the renamed trim presented the first frame in 157 ms in that build.

## Reproduce

Use the pinned Windows native bundle, prepend its `bin` to `PATH`, and set `HLOUIS_NATIVE_DIR`, checkout-local `CARGO_TARGET_DIR`, and `CARGO_INCREMENTAL=0`. Set `HLOUIS_FFMPEG` and `HLOUIS_FFPROBE` to the bundle's tools for the generated media tests. Keep `TEMP` and `LOCALAPPDATA` inside the checkout for isolated runs.

```powershell
cargo fmt --all --check
cargo clippy --offline --workspace --all-targets -j 2 -- -D warnings
cargo test --offline --workspace -j 1
cargo build --offline --release -p app-native --example index_ui

$run = [Guid]::NewGuid().ToString("N")
$env:LOCALAPPDATA = Join-Path $PWD "target/instant-$run-before"
& target/release/examples/index_ui.exe $video --baseline --play
$env:LOCALAPPDATA = Join-Path $PWD "target/instant-$run-after"
& target/release/examples/index_ui.exe $video --play
& target/release/examples/index_ui.exe $video --warm --play
```

Use a fresh `LOCALAPPDATA` for each cold run and the same directory for its warm pair. `--baseline` selects Quick video, in-process BestSource verification and the pre-streaming audio gate in the same harness. `--preview --play` stops after first video, PCM and a clock advance. `--packet-preview --play` also waits for packet timing. Both preview modes cancel pending indexing. The full probe permits up to 45 minutes so it can record a slow 4K verification. Performance budgets apply independently of that observation window. Windows manages disk caching.

## Verification

`cargo fmt --all --check` and `cargo clippy --offline --workspace --all-targets -j 2 -- -D warnings` passed. Workspace tests passed before the final Vietnamese text correction. On the final tree, the workspace runs completed with intermittent failures in the existing DirectWrite system-font check and the `ui-video` and `hlouis-tools` scaling tests. Each of those targets passed in isolation. The media, frame-check, native editor, deferred playback, and new packet timing, risky-stream, and cache-reuse tests passed in the workspace runs.

## Open issues

- These are single before/after pairs. Three-run owner-PC acceptance, sustained playback while the 4K verifier is active, and a same-file Aegisub 3.5.1 trace remain open. Bench ceilings stay unchanged pending acceptance.
- Windows background mode imposed a hard 32 MiB working-set ceiling on this machine. With the ceiling, the 4K helper read only 19.8 MB in 60 s and spent 171 of 203 CPU seconds in the kernel. Relaxing only the helper ceiling let its resident set grow to about 352 MB and its read position advance to 211 MB in the next observation at 125 s. The code now applies that process-local adjustment at startup. P-core/E-core residency still needs a scheduler trace.
- Audio scrubs use the available PCM range. Audio outside the buffered range can be silent until decode reaches it. The existing spectrum viewport computation still runs on the UI thread.

## Files

- `bestsource-sys` shim and bindings add packet scanning, sequential video exactness and streaming audio.
- `media` owns the providers, Windows scheduling, isolated verification protocol and content-keyed cache. Its fixture checks PCM offset, packet seeking, verified timing and reuse after renaming.
- `keyframes` adds the portable nanosecond presentation map and remapping test. `playback` replaces timelines without stopping the clock or resetting the play range.
- `app-native`, `app-core`, `ui-shell`, `ui-video` and the English/Vietnamese catalog wire streaming sound, approximate preview, timing gates, activity and timeline changes through normal editor entry points.
- `app` dispatches helper mode before UI setup. The native examples measure open and playback. Cargo adds the existing workspace `keyframes` crate to `media`. Native library pins and the CI cache key are unchanged.
