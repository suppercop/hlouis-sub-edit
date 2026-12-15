# W23: saved video playhead vs. provisional metadata

Base: `f75394179cfff492b14403d46eb428effb0c64f7`.

Status: Windows headless red/green verified; native acceptance pending. The test-only commit
must be integrated together with its production repair.

## Expected failure

The linked ASS saves Video Position 17. The fixture uses a 640×360 script and a 640×360 fake video provider with enough frames. It selects the linked source, then queues a non-refined `VideoReady` and a stale frame-0 `VideoRefined` (native PacketReady) before a single `media_pre_show` poll. A second case also queues a stale verified refinement (native ExactReady). The expected outcome is frame 17 at its time on the newest timeline, unchanged zoom, and a request for frame 17 sent to the backend. The newer timing-table/rate, frame limits and keyframes must all be adopted.

Positive controls are Ready-only; a later user step whose fresh provider position maps to a different frame on the newer timeline; and replacing the video before startup has finished, with an old-provider event left in that retired queue. All controls use the matching-size fixture and explicitly disable active-line autoscroll for the post-poll pass to isolate callback ordering. Use `cargo test --locked --offline -j2 -p app-core --lib w23_linked_playhead -- --test-threads=1` once the build coordinator assigns the cache. A genuine baseline result is three passing controls, one failing regression; the old controller lands on frame 0 although it accepted the latest timeline and the authored zoom.

## Bounded production repair

`apply_initial_meta` hands authored position to `apply_project_video_view`. Its first provider seek request may not leave until `media_post_show`. Native Quick/BestSource can publish a startup refinement before that request, and `apply_refined_meta` currently uses its position tuple unconditionally. Keep As Is only closes a UI modal; it is not a seek.

Scope the fix around the transport's *in-flight restored project playhead*. Retain the still-unfulfilled frame intent across initial/refined metadata, owned by this source open and subtitle view; the filename alone is not a generation. Apply newer timecodes, frame bounds, keyframes and refinements normally. An older provider startup position must not win over the pending project seek: use the saved frame index bounded by the latest timeline and derive its time from the effective timecodes. Let the normal frame-request path present that target again if needed. Avoid declaring the restoration complete when only the controller moved; ideally retire it on provider presentation/acknowledgment for the current source, with existing refined timeline and exact-frame semantics respected.

The latch must not replay an old saved position over a subsequent user step, seek or play/scrub operation, or leak across a new video/provider or document. Explicit navigation supersedes restored intent; a fresh refinement for the newer intent remains usable. Keep usual position remapping when there is no outstanding restored intent; do not globally discard provider positions. One-way decoder positions should gain request correlation only if the existing presentation/request state cannot establish ownership in this bounded case. If dealing with a provisional frame-count underestimate is necessary for the same startup latch, keep the original authored frame before clamping; don't introduce a second global seek policy.

Review normal playback/verification, loaded sidecar timecodes and track switches before integration. Native acceptance later should use a cold Quick/BestSource clip longer than 17 frames with distinguishable neighboring frames, a linked project authored at frame 17, and an active line at a different time. Repeat on a warm or exact source and with matching resolution first; optionally repeat through Keep As Is. Read actual controller position through Video > Jump To (then Cancel) in addition to the editable time readout. Test a new user seek and switch-video on the same build. The specific native callback order remains unverified until reproduction or tracing on that fresh application build.

## Observed verification

- Test-only baseline: 3 controls passed and the same-poll stale callback regression failed,
  moving the controller to frame 0 rather than frame 17.
- With the repair: 5 focused tests and 17 existing H11 tests passed in one warm app-core
  test build. The added delayed-refinement case verifies that queuing the seek does not
  acknowledge it; confirming exact presentation allows the later valid refinement normally.
- The guard is deliberately limited to an outstanding paused project restore. A new source,
  track, document, or changed/playing controller supersedes it. This is not general request
  correlation for stale decoder callbacks after an unrelated manual seek.
- No desktop build or UI run was performed here; Windows acceptance should still verify
  the original prompted reopen and separate warm/accurate and deliberate navigation cases.
