# Windows instant video open

## Design

- The native editor opens its quick video decoder and its linear PCM stream independently. The PCM worker decodes to EOF and can grow the cache beyond the header estimate. A second decoder opens on demand, seeks with codec preroll (at least 200 ms), and fills the requested 65,536-frame block and its neighbors. Both use the same container origin. Playback starts as soon as its first block arrives or the 50 ms deadline expires. The sequential decoder replaces provisional PCM and updates the corresponding waveform and spectrum ranges.
- A demux-only pass reads video packet PTS, DTS, byte positions and keyframe flags. It sorts the records by presentation timestamp and installs the timing and seek anchors on the open quick decoder. The packet map is usable for progressive H.264, HEVC, AV1 and VP9 in MKV/MP4-family containers with unique, present timestamps and no discarded or corrupt packets. The fallback uses sequential decode ordinals and the demuxer's seek points.
- The desktop executable launches a video-only verifier. It starts in Windows background mode with EcoQoS and lifts the hard working-set ceiling imposed by background mode. After 2.5 seconds of foreground inactivity on AC, the monitor sends Idle over the control pipe. The helper leaves background mode, switches to Below Normal, and clears EcoQoS. Input or playback puts the helper back in background mode and reapplies the working-set adjustment. Battery operation uses EcoQoS. FFmpeg's thread count is chosen at open by the codec and size policy. The worker kills and reaps the helper on cancellation. Optional sibling preindex uses the same helper and staging path.
- Both passes expose a pure Rust presentation map in `keyframes`. The verified BestSource decoder replaces the quick decoder on the worker. The worker maps the displayed PTS to the verified frame, keeps the existing image visible, and publishes timing and frame number together. Frame renumbering produces one localized notice. The existing Aegisub frame-boundary conversions and BestSource RFF setting apply. Subtitle event times are untouched.
- The verified video index uses the file size and five 64 KiB content samples. Native verification writes into a unique sibling `.tmp` directory. The parent checks the source fingerprint and opens the staged index for validation, closes it, atomically renames it, and loads the installed index. A completed index is reused after moving or renaming a file with the same fingerprint.

## What is approximate

Before the packet map arrives, frames decoded in sequence from frame zero have exact ordinals. A jump outside that range shows the preceding accessible seek point and marks the frame readout with `~`. Frame commands and timing snaps on that view are blocked. Eligible packet timing is usable as soon as it is installed, and a seek uses the actual decoded PTS to confirm the target. MPEG transport streams and other containers without trusted packet timing use the decoded prefix streamed by the verifier. Seeking to a timestamp in that prefix can confirm the exact frame before the whole index is installed. The audio waveform and spectrum include on-demand PCM while the sequential pass fills the rest.

## Where indexing time goes

Measured with the pinned FFmpeg on the owner files using Windows-managed file caching. The demux row reads the whole file in one pass. Decode and checksum rows stop after 1,000 video frames. The checksum pair uses the same planar format on both paths and D3D11VA includes `hwdownload`. The difference between software decode and software checksum includes FFmpeg's raw output and checksum costs, so it is an estimate of incremental hashing overhead. These are FFmpeg wall times and use a different hash from BestSource's XXH3.

| Video | Full demux | Software decode, 1,000 frames | Software checksum | D3D11VA checksum | Differing checksum rows |
| --- | ---: | ---: | ---: | ---: | ---: |
| Look Back, 4K HEVC Main 10 | 15.09 s | 5.57 s | 7.19 s | 11.04 s | 0 of 1,000 |
| Fool Night E01, AV1 Main 10 | 1.28 s | 1.57 s | 2.00 s | 4.34 s | 0 of 1,000 |
| TANK.CHAIR E08, H.264 | Not timed | Not timed | 1.91 s | 2.71 s | 0 of 1,000 |

The packet pass is a small part of the reported Look Back wait. At 5.57 seconds per 1,000 frames, software decode alone is on the scale of minutes for a feature-length 4K video. The checksum trial adds 1.62 seconds per 1,000 frames. A separate read-only sequential pass read 11.55 GB in 8.89 s (Look Back), 1.02 GB in 0.99 s (TANK.CHAIR), and 773 MB in 0.63 s (Fool Night). These are filesystem read times with Windows-managed caching. A second 1,000-frame checksum pair used four threads on both sides. Software and D3D11VA took 12.93 and 13.63 s on Look Back, 3.31 and 5.97 s on Fool Night, and 2.29 and 2.77 s on TANK.CHAIR. All checksum rows matched again. The verifier uses software and the existing BestSource hashing path. The verified preview can still use Sol-2 D3D11VA.

## Sol-3 editor timings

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

The initial full TANK.CHAIR trial overlapped builds and included an exploratory helper-only memory-priority adjustment. Its warm reopen used the verified cache and reached first video in 550 ms. A follow-up on a 12-second trim measured the same isolated software pass with four, eight, and 14 decoder threads at 2.205, 2.366, and 2.775 s. The Sol-3 helper used a four-thread cap for sources up to 1080p.

A paired startup diagnostic under active builds moved Look Back from 142.17 s to first PCM (142.20 s to WASAPI clock advance) down to 1.015 s (1.050 s to clock advance). Its first video frame moved from 487 ms to 265 ms. The packet map arrived at 25.95 s in that run.

A four-thread Look Back trial reached 1.49 GB of source reads at 294 s into verification. I stopped that trial to tune the 4K cap. On a read-only-derived 30-second 4K sample, the isolated verifier took 14.175 s at four threads, 8.688 s at eight, and 7.073 s at twelve. The Sol-3 helper used up to eight for sources above 1080p and requested EcoQoS throughout verification. Core placement still needs a scheduler trace.

A 12-second TANK.CHAIR trim verified through the helper in 6.557 s with 5.483 / 9.162 ms UI p50 / p99 while exercising playback. Its first PCM and first video arrived in 215 and 238 ms. The same test file, renamed after closing, reopened from the verified cache with first PCM in 194 ms and first video in 199 ms.

The release build with the working-set adjustment verified the same 12-second trim in 1.807 s. An existing verified cache for the renamed trim presented the first frame in 157 ms in that build.

## Sol-4 Windows trials

The scheduler trial used a fresh persistent cache for each cold open on AC. The harness sent no playback or typing input during those runs. The helper was observed at Below Normal priority during Look Back. Windows managed the disk cache. The old values come from the paired Sol-3 report above. The original TANK.CHAIR E08 fixture was unavailable at its recorded path, so the local `[HLouis] TANK CHAIR - 08 (TV).mkv` encode was timed separately.

| Input | Old in-process full verify | Sol-3 helper full verify | Sol-4 scheduled AC verify |
| --- | ---: | ---: | ---: |
| Look Back 4K HEVC | 605.261 s | 1,377.238 s | 744.383 s |
| TANK.CHAIR E08, original fixture | 37.888 s | 151.997 s | Unavailable |
| TANK.CHAIR E08, local TV encode | 72.229 s | — | 92.254 s |
| Fool Night E01 AV1 | 67.638 s | 190.140 s | 65.753 s |

The active probe plays the first five seconds while injecting and confirming edit-box typing in the 20,000-row editor. It samples CPU-side egui frame time while indexing is visible. Both modes use the same editor harness. The before mode uses the legacy in-process verifier and audio gate. The scheduled modes use a separate helper and the streaming audio path.

| Input | UI p50 / p99 before | UI p50 / p99 after | First nonzero PCM after at 87% / 77% / 64% |
| --- | ---: | ---: | ---: |
| Look Back 4K HEVC | 25.581 / 43.016 ms | 14.054 / 107.929 ms | 56.44 / 79.63 / 51.72 ms |
| TANK.CHAIR E08, local TV encode | 5.502 / 9.196 ms | 4.147 / 41.179 ms | 45.91 / 53.72 / 59.31 ms |
| Fool Night E01 AV1 | 4.813 / 10.681 ms | 4.447 / 47.414 ms | 46.87 / 31.35 / 37.30 ms |

Each after scrub initially returned silence from an empty range. The probe measures the first nonzero mono PCM read with a 1 ms polling interval. All nine legacy probes reached the 10-second timeout. The 87% legacy trials started with cold indexes. The independent 77% and 64% trials reused only the audio index and started with fresh PCM caches.

The active repeat measured 13.526 / 101.183 ms for Look Back, 3.579 / 47.762 ms for the local E08 encode, and 3.545 / 27.559 ms for Fool Night. The Look Back trial with the DX12 preview configured measured 12.929 / 104.351 ms. The cold scheduler trials preceded the final sparse audio seek and active pacing refinements. The audio and active UI rows use the final release probe.

The codec fixture uses a generated 48 kHz chirp and compares i16 PCM across three 65,536-frame blocks. Maximum sample differences were 51 for AAC, 28 for Opus, and 0 for E-AC-3 and FLAC. The FLAC fixture also matched exactly when seeking through video cues in an interleaved MKV.

The helper integration test seeks into the streamed prefix of both `.ts` and `.m2ts` inputs while Quick is still the active provider, then checks pixel equality against the verified decoder. It also checks that sibling preindex installs only the video index, the staging directory is cleaned up, and the installed index reopens warm.

## Sol-4b playback and typing trace

The release probe used fresh index caches, the same 20,000-row script, five seconds of playback with confirmed edit-box input, and the same Look Back, local TANK.CHAIR E08, and Fool Night E01 files. All reported UI samples were taken while indexing was visible. Each span uses the same monotonic clock. The trace distinguishes UI work, background work, and waits in the helper's stdout reader.

| File | Frames above 16 ms across three baseline runs | Largest measured UI span on those frames | Next contributors |
| --- | ---: | --- | --- |
| Look Back 4K HEVC | 316 | RGBA texture preparation on 296 frames, up to 21.17 ms. PCM reads dominated the other 20 frames, up to 319.13 ms. | Full-script subtitle push up to 11.34 ms |
| TANK.CHAIR E08 | 19 | PCM reads on 18 frames, up to 82.54 ms | Subtitle push on one frame, up to 8.60 ms. RGBA preparation up to 5.89 ms. |
| Fool Night E01 AV1 | 19 | PCM reads on 18 frames, up to 76.32 ms | Subtitle push on one frame, up to 8.26 ms. RGBA preparation up to 5.69 ms. |

Every individual PCM read longer than 16 ms overlapped a decoder cache write. The longest reads occurred inside spectrum refreshes. The measured FFT work outside those reads peaked below 0.6 ms per slow frame. Playback-start readiness checks took at most 0.05 ms on the UI thread. Partial-index merges peaked at 0.07 ms and scheduler control writes at 0.22 ms, both on the verifier monitor. The dedicated pipe reader could wait 301 ms for a line. Look Back had no helper traffic in the sampled interval. The default spectrum mode exercised spectrum refreshes and did not call the waveform query.

Native spectrum refresh now runs on a worker, reuses overlapping PCM windows within a job, and coalesces refreshes with one viewport job in flight. The sparse audio worker opens its independent decoder alongside the sequential decoder, ahead of the first scrub. Sequential and sparse decode updates carry their PCM ranges so unrelated updates do not restart the viewport job. The software video worker supplies a prepared egui image, reusing opaque RGBA storage. Playback sends text amends against a full script snapshot so the video worker owns ASS serialization and loading. Hardware playback keeps the subtitle overlay separate from the YUV planes, reuses it on libass's unchanged result, and calculates the dirty rectangle on the video worker. The UI uploads that rectangle from the new overlay. The shader limits compositing to the current overlay bounds so a seek or edit can remove old pixels without uploading a full-frame clear.

Across three runs per build, each current run met the 40 ms 4K and 12 ms 1080p p99 targets and improved p50. The table reports the median of each run's p50 and p99, the largest observed frame time, and counts summed across all three runs. All times are milliseconds.

| File | UI samples, baseline → current | p50 | p99 | Max | Frames >16 ms | Frames >33 ms |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Look Back 4K HEVC | 833 → 1,004 | 13.577 → 0.899 | 109.870 → 4.227 | 335.336 → 6.561 | 316 → 0 | 19 → 0 |
| TANK.CHAIR E08 | 904 → 936 | 3.856 → 0.895 | 29.077 → 1.763 | 87.001 → 5.463 | 19 → 0 | 10 → 0 |
| Fool Night E01 AV1 | 905 → 953 | 4.169 → 0.870 | 32.642 → 1.774 | 81.348 → 4.987 | 19 → 0 | 9 → 0 |

An additional Look Back run with DX12 configured took 0.884 / 4.734 / 6.749 ms (p50 / p99 / max), with 0 of 339 UI samples above 16 ms.

### Scrub first PCM

The first interleaved series exposed a Look Back regression at the first scrub, from 66.25 to 106.20 ms median. The subsequent build opens the sparse decoder in parallel with sequential decoding. The final comparison ran five pairs per file, alternating binary order and opening each in a fresh cache. Each run scrubbed to 87%, 77%, and 64%, in that order. The first three columns show per-build medians. The paired differences are medians of current minus baseline within each pair.

| File | First PCM at 87% (ms) | At 77% (ms) | At 64% (ms) | Paired differences at 87% / 77% / 64% (ms) |
| --- | ---: | ---: | ---: | ---: |
| Look Back 4K HEVC | 95.45 → 81.60 | 56.02 → 55.33 | 42.97 → 44.23 | -13.85 / +4.26 / +0.89 |
| TANK.CHAIR E08 | 62.71 → 70.72 | 49.02 → 49.72 | 56.64 → 53.69 | -1.68 / +0.05 / -0.76 |
| Fool Night E01 AV1 | 27.13 → 29.72 | 23.11 → 20.71 | 33.47 → 35.81 | -2.89 / +0.33 / +2.34 |

All 45 current scrub probes produced nonzero PCM within 95 ms. One baseline and one current Fool Night target already had nonzero PCM on the first read. Median startup PCM was 667.00 → 661.11 ms for Look Back, 482.60 → 464.37 ms for TANK.CHAIR, and 495.75 → 480.79 ms for Fool Night.

### Verification

Formatting, workspace Clippy with warnings denied, and the full workspace test suite passed on Windows. The DX12 readback test matched the legacy composite pixel for pixel for static, moving, and karaoke subtitles, including backward seeks, subtitle and style reloads, and transitions to frames without subtitles. The workspace run also passed the sparse-versus-sequential PCM fixture and the verifier helper integration test.

## Sol-5 hardware playback

The D3D11VA seek hash still uses BestSource's canonical XXH3 stream of Y, U and V bytes. The AVX2 implementation shifts P010 to 10-bit planar sample values and separates both chroma planes in one pass over the readback. FFmpeg's runtime CPU flags select the implementation. The scalar and AVX2 paths match a planar reference on padded and tightly packed, odd-size NV12 and P010 fixtures. During clock-driven playback of a full index, the next frame from an already positioned decoder can skip the hash when its PTS matches the index and the adjoining indexed PTS values are unambiguous. Seeks and decoder realignment still verify hashes.

The video worker queues decoded YUV readbacks and renders subtitles when it sends the requested frame. It can keep up to four future frames, subject to the decoder adapter's DXGI memory headroom and a host-memory window that includes the current frame. With enough adapter headroom, that allows three future frames on the Look Back fixture. A seek or timeline replacement discards the queue. Pausing moves the nearest queued frames into the 64 MiB clean-frame cache so stepping and paused subtitle redraws can reuse them.

The 60-second release probe uses the same files, Intel Iris Xe, 20,000 subtitle rows and 60 Hz offscreen DX12 rendering. CPU is editor process CPU divided by elapsed time and logical processor count. GPU decode is the mean of 56 one-second Windows GPU Engine `VideoDecode` samples for the editor PID. A frame is late if the transport has advanced past it when the UI first observes it. The probe counts unseen frames over the whole wall-clock window, including those at its tail. Seek-and-play measures the first UI observation of the exact requested frame at five separated positions.

One run per warm input was made with each build. The warm rows show Sol-4b → Sol-5. The cold row is Sol-5 only. The timed build preceded the final guard that preserves a seek boundary when a clock request replaces its target in the command queue. The native tests exercise that guard.

| Input | Interior unseen / tail unseen / shown late | Editor CPU | GPU decode | UI p50 / p99 (ms) | Seek-and-play median / worst (ms) |
| --- | ---: | ---: | ---: | ---: | ---: |
| Look Back 4K HEVC, warm | 6 / 7 / 18 → 0 / 7 / 6 | 9.01% → 8.15% | 8.50% → 10.88% | 2.511 / 8.465 → 2.398 / 8.032 | 349.47 / 622.36 → 350.53 / 599.24 |
| TANK.CHAIR E08 local 1080p HEVC, warm | 0 / 15 / 0 → 0 / 5 / 0 | 3.25% → 2.97% | 3.74% → 3.97% | 2.280 / 4.941 → 2.181 / 4.826 | 82.68 / 174.25 → 90.39 / 187.87 |
| Fool Night E01 1080p AV1, warm | 0 / 3 / 0 → 0 / 3 / 1 | 2.83% → 2.76% | 5.18% → 5.06% | 2.304 / 4.552 → 2.208 / 5.752 | 119.17 / 176.64 → 122.28 / 165.13 |
| Look Back 4K HEVC, verifier active | 29 / 2 / 1,383 | 16.66% | 0.00% | 8.009 / 15.775 | — |

The warm runs kept D3D11VA active. The cold Look Back trial started at packet-map readiness (17.661 s) and finished with the verifier still active. The editor used software preview throughout that window. The helper averaged 41.29% of logical CPU capacity over a separate 22.0-second sample inside the playback window. Distant seek-and-play continues to exceed the seek budget.

The five-second play-and-type probe interleaved three fresh-cache runs per build using the same setup as the Sol-4b probe. Every run had zero UI samples over 16 ms. These are medians of the per-run percentiles.

| Input | Sol-4b rerun p50 / p99 (ms) | Sol-5 p50 / p99 (ms) |
| --- | ---: | ---: |
| Look Back | 0.915 / 4.421 | 1.006 / 4.462 |
| TANK.CHAIR E08 local | 0.867 / 2.091 | 0.902 / 2.071 |
| Fool Night E01 | 0.900 / 2.099 | 0.893 / 1.816 |

Formatting, workspace Clippy with warnings denied, and the full serial workspace suite passed. This includes the native end-to-end timing budgets, frame-check, seek coalescing, paused YUV reuse, shader readback, and the odd-dimension hash fixtures. The first parallel workspace run hit the previously observed DirectWrite Japanese-coverage failure. That target passed in isolation and in the full serial run.

The release seek probe completed 80 deterministic hardware seeks per file. The clock-driven sequences matched strict hardware pixels and indexed PTS for 24 Look Back frames, 24 E08 frames, and 18 Fool Night frames. The strict Fool Night seek to frame 37,855 could not identify a hardware seek anchor in either build. In both builds, the software fallback matched a fresh indexed software decode at 1,578,869 ms.

### Look Back verifier diagnostic

On the 30.28-second video-only Look Back trim, a fresh in-process BestSource index took 3.432 s with 16 threads and 3.575 s with 12 threads (three-run medians). The isolated verifier took 3.923 s at 12 threads in Idle mode, 4.787 s at eight threads in Idle mode, and 6.706 s at 12 threads in Active mode (one run each, with the mode set over its control pipe). The legacy automatic count uses 16 threads on this PC, and the 4K helper policy caps the count at 12. The trim shows a cost for that cap and for running inside the helper, with a larger slowdown in Active mode. Attribution of the full 139 s difference still needs a full-file trace covering CPU placement, priority, and I/O.

## Sol-5b hardware preview during verification

The cold Sol-5 probe used QuickVideo from first display until the full index arrived. QuickVideo had no D3D11VA decode method, so packet-map readiness still left playback on the software preview. The verifier ran in a separate process with its own software decoder and index.

QuickVideo now opens a separate D3D11VA decoder once a trusted packet map is available. It accepts a hardware frame when its decoded PTS matches the packet target and uses that timestamp for subtitle rendering. On a paused open, the worker prepares and queues that hardware frame before publishing packet-map readiness, so the transport can start with the decoder and preview ready. During a short forward catch-up, the hardware decoder skips readback for frames that will not be shown and checks the requested frame's PTS. A packet mismatch can use the existing software preview for that request. Streams without a trusted packet map keep the existing preview until the verified index arrives. The completed BestSource index still uses the existing seek hashes and sequential checks.

In Active mode on sources above 1080p, the helper keeps Windows background CPU and I/O priorities and EcoQoS. Where the original affinity permits it, the helper runs on up to two logical CPUs while keeping its configured FFmpeg thread count. On AC, Idle restores the original affinity and the existing idle boost without restarting the decoder or losing index progress.

Pausing or reaching the worker's end frame redraws any pending subtitle edit. Text amends can use memory and file subtitles, and consecutive playback snapshots are coalesced. A failed sparse-audio request releases its duplicate guard without dropping a newer request. Failed video lookahead leaves the foreground request responsible for reporting errors. Chroma textures and upload strides round up for odd 4:2:0 dimensions.

Native playback and paused subtitle updates share a monotonic epoch. The playback method accepts the transport's epoch through `set_playback_subtitles_with_epoch`. The existing entry point advances the native epoch locally until the transport call is switched.

### Cold Look Back 4K HEVC

The release probe used the same Iris Xe and DX12 setup, 20,000-row script, fresh index cache and 60-second window as Sol-5. The verifier was still active when playback ended. The GPU counter used 56 one-second samples. The helper was observed with its affinity set to two logical CPUs while the editor retained its original affinity.

| Build | Interior unseen | Tail unseen | Shown late / expected | Editor CPU | GPU decode | UI p50 / p99 | Packet timing and audio ready |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Sol-5 | 29 | 2 | 1,383 / 1,439 (96.11%) | 16.66% | 0.00% | 8.009 / 15.775 ms | 17.661 s |
| Sol-5b run 1 | 0 | 1 | 11 / 1,439 (0.76%) | 6.12% | 11.83% | 2.374 / 8.582 ms | 18.608 s |
| Sol-5b run 2 | 8 | 2 | 18 / 1,439 (1.25%) | 6.62% | 9.60% | 2.350 / 9.401 ms | 18.096 s |
| Sol-5b final, trace enabled | 0 | 1 | 8 / 1,439 (0.56%) | 6.60% | 10.74% | 2.383 / 9.007 ms | 18.061 s |

Verifier CPU averaged 12.20%, 12.08% and 12.08% of the machine's logical capacity over 57.5, 57.4 and 58.1 seconds. The Sol-5 sample averaged 41.29% over 22 seconds. The first two Sol-5b runs preceded the catch-up readback change. The second missed eight frames around 50 seconds. All three used hardware to the end and met the UI p99 budget. The first and final runs met the interior-miss and late-frame targets.

In the final run, hardware decode and readback held the video worker for 27.749 ms at p99 and 38.632 ms at worst. The longest UI frame was 28.993 ms, including 26.423 ms in YUV upload. The burst from run 2 did not recur, so its initial trigger remains unknown.

### Warm playback

One 60-second run per verified input used the same caches and probe as Sol-5. All unseen frames in these three runs were at the tail of the wall-clock window.

| Input | Interior unseen / tail unseen / shown late | Editor CPU | GPU decode | UI p50 / p99 | Seek-and-play median / worst |
| --- | ---: | ---: | ---: | ---: | ---: |
| Look Back | 0 / 8 / 9 | 8.05% | 9.83% | 2.405 / 8.893 ms | 334.88 / 596.92 ms |
| TANK.CHAIR E08 local | 0 / 4 / 0 | 3.05% | 3.68% | 2.151 / 5.140 ms | 88.11 / 169.20 ms |
| Fool Night E01 | 0 / 3 / 0 | 2.76% | 4.78% | 2.253 / 5.188 ms | 117.66 / 167.25 ms |

### Verification speed

The standalone helper ran the same 30.28-second Look Back trim with 12 configured FFmpeg threads and a fresh index for each run. Each Active trial renewed the control byte every 120 ms to keep the same pacing used during playback. Each Idle trial sent the idle control byte once. These are medians of three interleaved trials per mode and build.

| Mode | Sol-5 | Sol-5b |
| --- | ---: | ---: |
| Sustained Active | 7.788 s | 27.011 s |
| Idle | 3.952 s | 3.933 s |

Sustained Active verification took 3.47× as long on this trim. Idle throughput was within 1% of Sol-5. Full-file verification wall time during editing depends on the fraction of time spent in Active mode and has yet to be measured.

### Regression checks

Formatting, workspace Clippy with warnings denied, and the full workspace suite passed on Windows. The regressions cover pending subtitle redraw on pause and end, memory and file text amends, a missing subtitle file, same-position audio retry, speculative decode errors, odd 4:2:0 uploads, epoch ordering, command coalescing and the Active affinity limit.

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
# Use separate fresh LOCALAPPDATA directories for these cold probes.
$env:HLOUIS_FRAME_TRACE = Join-Path $PWD "target/instant-frame-spans.csv"
& target/release/examples/index_ui.exe $video --activity-preview
Remove-Item Env:HLOUIS_FRAME_TRACE
& target/release/examples/index_ui.exe $video --scrub-preview
& target/release/examples/index_ui.exe $video --baseline --scrub-preview --scrub-point=77
cargo test --offline -p media --test verify_helper
cargo test --offline -p app-native --lib sparse_decoder_matches_sequential_sample_positions -- --nocapture
```

For Sol-4b, compare the trace-only build of `fd05908` and the current release build using `--activity-preview`. For first PCM, run `--scrub-preview` on each binary with a fresh directory and alternate which binary runs first in each pair. Both binaries use Sol-4 streaming audio and the verifier helper in this comparison.

For Sol-5, build `app-native --example hw_playback` and `media --example hw_seek` in release. Run `hw_playback VIDEO hardware` with a verified index and `hw_playback VIDEO hardware --indexing` with a fresh cache. The indexing mode waits for available video timing with verification in progress. Sample `\GPU Engine(*)\Utilization Percentage` during the playback window and select this process's `engtype_videodecode` instances. Use `hw_seek VIDEO CACHE_DIR hardware --check-sequential` to check deterministic seeks and compare optimized playback pixels with strictly hash-verified hardware frames.

For the Sol-5b diagnostic, set `HLOUIS_FRAME_TRACE` to a writable CSV path before running `hw_playback` to capture playback-frame, hardware-decode and UI upload spans.

Use a fresh `LOCALAPPDATA` for each cold run and the same directory for its warm pair. `--baseline` selects Quick video, in-process BestSource verification and the pre-streaming audio gate in the same harness. `--preview --play` stops after first video, PCM and a clock advance. `--packet-preview --play` also waits for packet timing. Both preview modes cancel pending indexing. The full probe permits up to 45 minutes so it can record a slow 4K verification. Performance budgets apply independently of that observation window. Windows manages disk caching.

## Sol-4 verification

`cargo fmt --all --check`, `cargo clippy --offline --workspace --all-targets -j 2 -- -D warnings`, and `cargo test --offline --workspace -j 2 --no-fail-fast` passed on Windows. The review regressions cover packet remap followed by subtitle reload, playback cache and subtitle reload behavior, oversized 8K frames, scheduler startup and pause hysteresis, and staging-directory and file modification times.

## Sol-3 verification

`cargo fmt --all --check` and `cargo clippy --offline --workspace --all-targets -j 2 -- -D warnings` passed. Workspace tests passed before the final Vietnamese text correction. On the final tree, the workspace runs completed with intermittent failures in the existing DirectWrite system-font check and the `ui-video` and `hlouis-tools` scaling tests. Each of those targets passed in isolation. The media, frame-check, native editor, deferred playback, and new packet timing, risky-stream, and cache-reuse tests passed in the workspace runs.

## Open issues

- Three-run quiet owner-PC acceptance and a same-file Aegisub 3.5.1 trace remain open. Full-file verification timings are from Sol-4. The reserved transport call site still needs to pass its own epoch to the new playback method.
- Look Back and the local E08 encode still take longer than the in-process verifier. The original E08 and battery verification measurements remain open.
- Windows background mode imposed a hard 32 MiB working-set ceiling on this machine. With the ceiling, the 4K helper read only 19.8 MB in 60 s and spent 171 of 203 CPU seconds in the kernel. Relaxing only the helper ceiling let its resident set grow to about 352 MB and its read position advance to 211 MB in the next observation at 125 s. The code now applies that process-local adjustment at startup. P-core/E-core residency still needs a scheduler trace.
- Non-native providers can still use the synchronous spectrum viewport renderer.

## Files

- `bestsource-sys` shim and bindings add packet scanning, sequential video exactness and streaming audio.
- `media` owns the providers, Windows scheduling, isolated verification protocol and content-keyed cache. Its fixture checks PCM offset, packet seeking, verified timing and reuse after renaming.
- `keyframes` adds the portable nanosecond presentation map and remapping test. `playback` replaces timelines without stopping the clock or resetting the play range.
- `app-native`, `app-core`, `ui-shell`, `ui-video` and the English/Vietnamese catalog wire streaming sound, approximate preview, timing gates, activity and timeline changes through normal editor entry points.
- `app` dispatches helper mode before UI setup. The native examples measure open and playback. Cargo adds the existing workspace `keyframes` crate to `media`. Native library pins and the CI cache key are unchanged.
