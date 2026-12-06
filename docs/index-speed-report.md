# Windows BestSource indexing

## Measurement

The laptop has an i7-1260P (four P-cores with SMT and eight E-cores) and Intel Iris Xe. The timed source was the completed Sample 1080p H.264 1080p H.264 MKV. “Cold” means a fresh or disabled BestSource index. Windows file caching was left under OS control. CPU is process CPU time divided by wall time and 16 logical processors. The UI probe runs the native editor and its real media workers inside an egui harness at a paced 60 Hz with 20,000 subtitle rows. Its frame time covers the CPU side of the egui frame. GPU presentation and PC-wide latency require a separate desktop trace.

| Sample 1080p H.264 scenario | Audio index | Video index | Total | CPU | UI p50 / p99 |
| --- | ---: | ---: | ---: | ---: | ---: |
| Baseline `first_open`, cold passes with persistent cache | 2.28 s | 35.1 s | — | 51% during video | — |
| Baseline serial, 14 video threads, cache disabled | 3.75 s | 38.24 s | 43.12 s | 44.9% | — |
| Overlap trial, 14 video threads, cache disabled | 4.95 s | 37.37 s | 38.15 s | 49.8% | — |
| Overlap trial, 16 video threads, cache disabled | 6.73 s | 37.05 s | 37.89 s | 54.3% | — |
| Overlap trial, 8 video threads, cache disabled | 4.43 s | 46.84 s | 47.62 s | 32.9% | — |
| Baseline native editor, fresh index directory | — | — | 38.32 s | 48.8% | 0.930 / 7.140 ms |
| Paired busy-run baseline native editor | — | — | 54.01 s | 46.5% | 1.123 / 9.473 ms |
| Paired busy-run candidate native editor | — | — | 50.41 s | 49.9% | 1.069 / 8.377 ms |
| Paired busy-run baseline video only, cache disabled | — | 62.70 s | 63.85 s | 44.0% | — |
| Paired busy-run AVX2 candidate video only, cache disabled | — | 53.66 s | 54.68 s | 46.2% | — |

The baseline first frame took 58 ms in `first_open` and 122 ms in the initial native editor harness run. Cached exact reopen took 153 ms in `first_open` and 259 ms in the candidate editor harness under build load. Both are within the 500 ms budget. The paired runs had active background builds and started with separate empty caches. First frame was 124 ms on the busy baseline and 144 ms on the busy candidate. The candidate finished 6.7% earlier with 11.6% lower egui p99. The process used approximately 402 core-seconds in both runs. A candidate run concurrent with full-file AV1 indexing and builds took 69.43 s with 10.815 ms p99. These candidate timings predate the final ordering check that waits for the audio outcome before publishing the exact video. Audio finished first on the timed clip. The serial and overlap trial totals include a representative audio read and four video seeks.

## Changes and trade-offs

- Start independent audio and video passes on local volumes that report no seek penalty, with at least eight logical processors. Both local test volumes report no seek penalty. Retain serial audio-first scanning on other volumes. Keep audio-first progress and publish the full video index after audio reports its outcome. Partial video data can serve progressive seeks as it arrives. The existing immediate-first-frame and persistent-cache paths are used in both cases.
- Keep a two-thread reservation for foreground work. Compared with the 14-thread overlap trial, using all 16 threads saved 0.26 s while adding 4.5 percentage points of CPU and delaying audio by 1.78 s.
- Use AVX2 for software frame hashing when FFmpeg's runtime CPU flags permit it. The hash still covers the same visible plane bytes in the same order, with a stack-allocated streaming state and a single update for each contiguous plane. Baseline and candidate Sample 1080p H.264 video and audio index files were byte-identical. The video-only paired trial used 405 versus 450 core-seconds and finished the index 9.05 s earlier. The rest of the build uses the existing baseline instruction set.
- The orchestrating index threads request below-normal priority and EcoQoS. The editor process and UI thread request HighQoS. The bundled FFmpeg API has no creation hook to apply these settings directly to its internally spawned frame-decoder threads. [Windows QoS documentation](https://learn.microsoft.com/en-us/windows/win32/procthread/quality-of-service)
- Keep the default read buffer. FFmpeg audio demux-only trials with `-pkt_size` at 256 KiB and 1 MiB showed no consistent gain on Sample 1080p H.264. For the warm 5.58 GB Sample 1080p H.264 remux, default runs took 1.47–2.12 s, 256 KiB took 2.16–2.30 s, and 1 MiB took 2.15–2.26 s. These trials copied only the audio stream to the null muxer. [FFmpeg file protocol implementation](https://github.com/FFmpeg/FFmpeg/blob/master/libavformat/file.c)
- Filter only the missing-parameters warning for a stream identified as an attachment with no codec. The filter is scoped to BestSource stream probing. Other warnings and errors pass to FFmpeg's default log callback.

## Codec and hardware checks

The installed artifact matches the FFmpeg family pinned by `scripts/fetch-native.ps1`. Its decoder list includes H.264, HEVC, native AV1 and libdav1d, VP9, MPEG-2, Opus, and FLAC. No decoder-related pin or CI cache key change is needed. In the local test corpus, no VP9 appeared in the 18 successfully probed MKV/MP4 files. The remaining MKV had an invalid EBML header. The generated VP9 test uses libvpx-vp9.

| Input | Check |
| --- | --- |
| Sample 1080p H.264, H.264 and E-AC-3 5.1 | Full software index and random seek completed. |
| Sample 1080p HEVC, HEVC Main 10 and Opus stereo | Indexed 68,928 frames, read PCM, and sought to the first, middle, and last frames. |
| Sample 1080p H.264 remux, H.264 and FLAC 5.1 | Indexed 33,636 frames, returned six-channel PCM, and sought to the first, middle, and last frames. FFmpeg still reported the invalid channel-mask and H.264 reference warnings. |
| Sample 1080p AV1, AV1 Main 10, HDR10+, and Opus 5.1 | Indexed 37,861 frames, returned six-channel PCM, and sought to the first, middle, and last frames. The native editor loaded a six-channel source and its WASAPI playback clock reached 1,968 ms in a two-second playback run. The font attachment warnings disappeared and the Opus timestamp warnings remained visible. |
| Sample 4K, incomplete MKV | Quick open decoded a first frame. |
| Sample M2TS Disc 1 `00000.m2ts`, incomplete | Quick open decoded a first frame. FFmpeg retained the warning about missing end-of-file PTS. |

D3D11VA and software produced identical FFmpeg frame-hash rows for the first 2,500 frames each of Sample 1080p H.264 and Sample 1080p HEVC after NV12/P010 readback and conversion to the respective software planar format. The H.264 hash pass took 21.2 s via D3D11VA versus 26.4 s on software. HEVC Main 10 took 36.3 s versus 33.7 s. The first 24 Sample 1080p AV1 AV1 frames also matched using FFmpeg frame CRCs. Those passes include the cost of FFmpeg's output hashing and do not establish frame-exact random seek through a BestSource hardware index. BestSource keeps its software decode path.

The inspected Sample 1080p AV1 midpoint preview looked dark and muted, with deep blacks. The source carries BT.2020/PQ and HDR10+ dynamic metadata. The current RGBA8 preview applies the YUV matrix and range through swscale. Accurate SDR preview would need PQ linearization, luminance mapping to the display target, BT.2020-to-BT.709 gamut mapping, and output transfer encoding before SDR subtitle compositing. HDR10+ metadata can guide the luminance map where available. [FFmpeg filter documentation](https://ffmpeg.org/ffmpeg-filters.html#tonemap)

## Verification

The generated test compares first-frame pixels and random-seek timestamps and pixel hashes against linear decode for H.264, HEVC Main 8, VP9, MPEG-2 TS, and 10-bit AV1. It also reads all six Opus channels. HEVC Main 10 coverage uses Sample 1080p HEVC because the bundled software HEVC encoder exposes only 8-bit output. The native test fixtures use the bundled OpenH264 encoder so the editor and audio gate tests exercise actual media.

`cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, and `cargo test --workspace` passed on Windows. This includes the six frame-check integration tests, native editor end-to-end test, and native audio gate test. All 19 released-profile BestSource integration tests also passed.

## Open issues

- WPR rejected the CPU profile with `0xc5585011` (performance profiling policy), leaving P-core/E-core residency and desktop presentation unmeasured.
- Quiet-machine three-run acceptance, a same-file Aegisub 3.5.1 run, and the ceiling ratchet are still outstanding.
- The full-file seeks succeeded but missed the editor's latency budget at distant frames. Midpoint reads took 321 ms (Sample 1080p AV1), 583 ms (Sample 1080p remux), and 651 ms (Sample 1080p HEVC) under concurrent build load.
- `rustup check` was blocked by access to its temp directory and `cargo outdated` is unavailable in this environment.

## Reproduce

Use the repo-pinned Rust toolchain, MSVC, and the checkout's native prerequisites. Point `HLOUIS_NATIVE_DIR` at the native bundle, prepend its `bin` to `PATH`, and use a checkout-local `CARGO_TARGET_DIR` with `CARGO_INCREMENTAL=0`.

```powershell
cargo run --release -p media --example first_open -- $video --skip-auto
cargo run --release -p media --example index_probe -- $video serial 14
cargo run --release -p media --example index_probe -- $video parallel 14
cargo run --release -p app-native --example index_ui -- $video
```

Use an empty, writable `LOCALAPPDATA` and `TEMP` under the checkout for the UI probe. Reuse the same `LOCALAPPDATA` and pass `--warm` to measure cached first frame. Pass `--play` on a cold run to verify that the native audio playback clock advances.

The D3D11VA comparison used the following frame-hash passes. Use `p010le` and `yuv420p10le` for Main 10 sources. Write both output files under the checkout.

```powershell
$ffmpeg = Join-Path $env:HLOUIS_NATIVE_DIR 'tools\ffmpeg.exe'
& $ffmpeg -v error -threads 14 -i $video -map 0:v:0 -frames:v 2500 -vf format=yuv420p -f framehash target/software.txt
& $ffmpeg -v error -hwaccel d3d11va -hwaccel_output_format d3d11 -threads 4 -i $video -map 0:v:0 -frames:v 2500 -vf 'hwdownload,format=nv12,format=yuv420p' -f framehash target/d3d11va.txt
$software = Get-Content target/software.txt | Where-Object { $_ -notlike '#*' }
$hardware = Get-Content target/d3d11va.txt | Where-Object { $_ -notlike '#*' }
Compare-Object $software $hardware -SyncWindow 0
```
