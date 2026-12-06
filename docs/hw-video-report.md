# Windows D3D11VA video preview

BestSource still builds and reads its software index. Quick open and progressive indexing use the existing software path. Once the complete index is available, the native editor can decode through D3D11VA for both direct seeks and frame requests from the playback clock. It verifies the seek anchor and each displayed frame against the software index. NV12 hashes use the visible Y rows followed by deinterleaved U and V rows. P010 uses the same order and shifts the 10-bit samples into the software hash's bit positions. The displayed frame's raw PTS, dimensions and format must also agree with the index. The subtitle timestamp comes from the index.

The first D3D11VA failure disables it for that open file. The worker retries the request with software BestSource and surfaces the underlying reason in the status bar. Unsupported codecs or profiles, failed device initialization, unsupported surfaces, and seek/hash/timestamp mismatches all use that route. A subsequent open gets a fresh hardware attempt. The software preview, FFMS2 fast-open fallback, audio clock and libass ASS parsing remain available. The FFmpeg, BestSource, and native CI cache pins are unchanged.

The worker reads D3D11 surfaces back as NV12/P010, verifies the index, and sends packed planes through its recyclable buffers. BestSource skips intermediate readbacks after identifying the seek position. The presenter reuses one Y, one UV, one subtitle and one RGB texture per size and depth. WGSL reproduces the pinned software preview's BT.601/709/2020 limited/full conversion, including its distinct 8-bit rounding and 10-bit chroma filtering. The frame carries the video matrix coefficients, primaries and transfer to the shader. The software preview's video-matrix selection and libass's script-matrix handling are preserved. BT.2020/PQ stays transfer-encoded, with a single point before subtitle composition for a future display transform.

Playback keeps one verified frame ahead on the worker. The playback clock still chooses the displayed frame. A direct seek, subtitle update or source change discards the speculative frame.

## Verification

The DX12 comparison on Intel Iris Xe passed on 36 generated frames. It packs NV12/P010 from the same decoded samples passed to the software RGBA converter and requires a maximum absolute channel difference of one byte. The test covers 8 and 10 bits, the three matrices, and both ranges.

The generated FFV1 fixture verifies that an unsupported hardware decode reports a reason and leaves software decoding available on the same index.

On Windows, `cargo fmt --all --check`, `cargo clippy --offline --workspace --all-targets -j 2 -- -D warnings`, and `cargo test --offline --workspace -j 1` passed. The workspace run includes BestSource integration tests, frame timing checks, the DX12 color comparison and the playback-command coalescing test. Both measurement probes built in release mode.

## Performance

The test machine was the i7-1260P laptop with 16 logical processors and Intel Iris Xe. The DX12 adapter reported driver 30.0.101.1660. The release pair launcher waited for builds to finish, and Windows managed the file cache.

The seek probe issues 40 fixed pseudorandom requests over the exact frame range, then repeats the same sequence on the open decoder. The repeat pass has an open BestSource decoder/cache and warm OS data where the OS retained it. The 40 decoded frames can exceed the memory cache. In each preliminary pair the software run populated an empty index directory and the hardware run reused it. The index-open time is excluded from the seek latencies. These are decode-to-buffer timings before wgpu upload.

The following preliminary release runs had overlapping background work and used the initial hardware path, before skipping intermediate readbacks. Times are milliseconds.

| Media | Software first pass p95 / worst | D3D11VA first pass p95 / worst | Software repeat p95 / worst | D3D11VA repeat p95 / worst |
| --- | ---: | ---: | ---: | ---: |
| Sample 1080p H.264, 1080p H.264 | 193.60 / 200.29 | 210.47 / 344.14 | 160.21 / 188.82 | 189.33 / 222.94 |
| Sample 1080p HEVC, 1080p HEVC Main 10 | 415.90 / 614.96 | 243.38 / 340.09 | 432.27 / 649.88 | 253.02 / 271.72 |
| Sample 4K, 3840×1920 HEVC Main 10 | 2967.71 / 4685.23 | 1257.35 / 2088.19 | 7537.60 / 8220.09 | 531.79 / 579.32 |
| Sample 1080p AV1, 1080p AV1 Main 10 (PQ) | 712.29 / 1045.02 | 255.86 / 580.53 | 364.87 / 587.29 | 253.79 / 385.94 |

The preliminary D3D11VA runs exceeded the 60 ms p95 and 150 ms worst-case budget. All 320 hardware requests across the four files returned index-verified frames. Fresh software index builds took 47.58 s, 176.73 s, 930.87 s and 104.07 s, respectively. The concurrent build load was especially high during the 4K pair.

## Follow-up release probes

The follow-up build skips intermediate D3D11VA readback and reuses the indexes from the initial run. Each seek pair launches a fresh process for each backend, then immediately repeats the request sequence in that process. No compiler or linker was active at the start of each probe.

| Media | Software first p95 / worst (ms) | D3D11VA first p95 / worst (ms) | Software repeat p95 / worst (ms) | D3D11VA repeat p95 / worst (ms) |
| --- | ---: | ---: | ---: | ---: |
| Sample 1080p H.264 | 162.13 / 189.20 | 128.73 / 190.60 | 146.05 / 171.54 | 78.44 / 89.20 |
| Sample 1080p HEVC | 389.07 / 560.85 | 139.97 / 263.54 | 411.34 / 694.79 | 121.84 / 143.75 |
| Sample 4K | 1093.29 / 1282.37 | 382.53 / 432.53 | 1009.28 / 1296.39 | 383.78 / 432.06 |
| Sample 1080p AV1 | 299.45 / 408.80 | 196.57 / 261.47 | 284.07 / 407.76 | 177.91 / 229.55 |

| Media, on-demand decode | CPU, software → hardware | Frames unseen in 60 s, software → hardware | UI p50 / p99, software → hardware |
| --- | ---: | ---: | ---: |
| Sample 1080p H.264 | 3.35% → 2.57% | 1 → 1 of 1,439 | 5.678 / 11.333 → 2.355 / 7.721 ms |
| Sample 1080p HEVC | 7.26% → 4.65% | 1 → 2 of 1,439 | 4.908 / 10.684 → 2.611 / 8.212 ms |
| Sample 4K | 20.42% → 11.57% | 5 → 20 of 1,439 | 21.289 / 36.771 → 3.123 / 15.610 ms |
| Sample 1080p AV1 | 6.46% → 3.35% | 2 → 2 of 1,439 | 5.977 / 13.129 → 2.352 / 6.989 ms |

All four follow-up seek pairs completed with D3D11VA active. Sample 1080p AV1 used P010 with BT.2020 matrix and primaries and SMPTE ST 2084 transfer. The other three files reported BT.709 and limited range. No hardware run on the named files triggered fallback.

### Playback with one frame of hardware lookahead

These pairs use the final release build and warmed video and audio indexes. The probe now prints the frame indices missed during the 60-second observation.

| Media | CPU, software → hardware | Frames unseen in 60 s, software → hardware | UI p50 / p99, software → hardware |
| --- | ---: | ---: | ---: |
| Sample 1080p H.264 | 4.16% → 2.57% | 1 → 2 of 1,439 | 5.834 / 10.229 → 2.446 / 7.451 ms |
| Sample 1080p HEVC | 7.62% → 4.40% | 1 → 1 of 1,439 | 5.369 / 11.595 → 2.100 / 7.477 ms |
| Sample 4K | 19.40% → 11.81% | 7 → 14 of 1,439 | 19.533 / 33.984 → 2.948 / 13.571 ms |
| Sample 1080p AV1 | 6.19% → 3.63% | 1 → 1 of 1,439 | 6.081 / 11.445 → 2.516 / 7.637 ms |

Sample 1080p H.264, Sample 1080p HEVC and Sample 1080p AV1 presented every frame before the final two frame indices in both modes. D3D11VA remained active throughout all four hardware runs.

Sample 4K missed 20 frames with on-demand D3D11VA and 14 with lookahead. Twelve of the hardware misses in the latter run occurred before the final two frames. The paired software run missed five before the final two frames.

## Reproduce

Use the pinned native bundle and MSVC on Windows. Keep `TEMP`, `LOCALAPPDATA`, and the index directory in the checkout for isolated runs. Set `HLOUIS_NATIVE_DIR`, prepend its `bin` to `PATH`, and set checkout-local `CARGO_TARGET_DIR` and `CARGO_INCREMENTAL=0`.

```powershell
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo build --release -p media --example hw_seek
cargo build --release -p app-native --example hw_playback

& target/release/examples/hw_seek.exe $video $indexDirectory software
& target/release/examples/hw_seek.exe $video $indexDirectory hardware

& target/release/examples/hw_playback.exe $video software
& target/release/examples/hw_playback.exe $video hardware
```

The playback probe runs the native editor at a paced 60 Hz with 20,000 subtitle rows and the normal playback clock. Both modes draw through the same offscreen DX12 renderer. CPU is process CPU time divided by wall time and logical processor count. It counts unique provider frames observed by the UI, reports the UI CPU frame percentiles and checks whether the hardware preview stayed active. Desktop scan-out and P-core/E-core residency require an external trace. `HLOUIS_SOFTWARE_VIDEO` selects the software preview in the desktop executable for paired runs.

## Open issues

- Random seeking still exceeds the 60 ms p95 ceiling on all four files. The worst-case 150 ms ceiling also remains open. Skipping intermediate readbacks helped. Each uncached target still requires decode from an indexed seek point and a synchronous surface readback.
- The zero-drop playback target remains open. The 4K lookahead run had fewer misses than the on-demand hardware run and still had more misses than the paired software run. The offscreen probe counts frames the editor observes in the timed window, including tail frames.
- P-core/E-core residency and desktop presentation were outside the recorded offscreen runs. A same-file Aegisub 3.5.1 trace and three-run acceptance remain outstanding.

## Files

- `bestsource-sys` build patch and shim wire D3D11VA into the indexed decoder and expose checked plane views.
- `media` wraps the plane lifetime and exposes exact-source decoding plus the paired seek probe.
- `render` supplies the wgpu conversion and subtitle compositing. `app-native` chooses the path, recycles frame buffers and presents the registered texture.
- `app`, `app-core`, `ui-video` and `i18n-catalog` wire the native texture and fallback notices through the normal editor.
- `app-native/tests/yuv_gpu.rs` compares GPU output with swscale and exercises the recoverable unsupported-codec path. `app-native/examples/hw_playback.rs` measures the editor playback loop.
