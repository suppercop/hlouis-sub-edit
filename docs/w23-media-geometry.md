# Video to script geometry contract

* The input is the **existing** ASS authoring space: PlayRes, explicit source
  override and any existing LayoutRes handling stay with the ASS engine. A
  historical video and its sample aspect ratio (SAR) cannot be recovered
  from PlayRes alone. Do not infer that old 720x576 coordinates meant 16:9.
* The destination for From Video, automatic adoption and resolution checks
  is the upright square-pixel canvas: round(coded width * SAR), coded height,
  then exchange axes for a quarter turn. Invalid/absent SAR means 1:1.
  Use the active rotation (including a manual override), never viewport
  zoom, pan, aspect preview, embedded bars or a presumed crop.
* Example: 720x576 at 64:45 gives 1024x576 (576x1024 on a quarter turn).
  Keep does not edit the document. Header only adopts the target without
  moving events. Resample uses the existing mode and transforms 1920x1080
  pos(240,120) to pos(128,64). Existing prompt preferences still apply.
* Decoding, tracking, pixel reads, renderer storage size and compositing
  remain in coded pixels. The renderer already pre-compensates pixel aspect
  for the presenter's stretch. Do **not** multiply ASS coordinates again.
  Video Details shows coded -> upright display if the two differ.
* The stream matrix and range must describe the source, before RGB
  conversion. Prefer tagged values representable by ASS. When the matrix is
  absent, retain the existing coded-size fallback. Do not infer the matrix
  from the SAR-normalized dimensions.

## Decoder regression (opt-in, headless)

Create these synthetic fixtures in a new empty folder with FFmpeg (libx264),
then set W23_SAR_FIXTURES to its absolute path when running the native test.
FFmpeg's +90 metadata denotes counterclockwise; the renderer stores clockwise
degrees, so these two remuxes expect 270 and 90 respectively.

~~~sh
ffmpeg -f lavfi -i color=gray:s=720x576:r=25:d=0.4 -vf setsar=64/45 -pix_fmt yuv420p -color_range tv -colorspace bt709 -c:v libx264 sar64x45.mp4
ffmpeg -display_rotation 90 -i sar64x45.mp4 -c copy sar64x45-rot90.mp4
ffmpeg -display_rotation 270 -i sar64x45.mp4 -c copy sar64x45-rot270.mp4
ffmpeg -f lavfi -i color=gray:s=1280x720:r=25:d=0.4 -pix_fmt yuvj420p -color_range pc -colorspace smpte170m -c:v libx264 square-hd-601-pc.mp4
~~~

From the workspace with the native runtime on PATH:

~~~sh
cargo test --locked -p app-native --lib w23_sar_source_tags -- --ignored
~~~

The test opens each clip through Quick, BestSource and FFMS2 and supplies
only the first VideoReady metadata to the host. No later rotation event or
GPU preview is needed. The expected ASS matrices are TV.709 (anamorphic
SD) and PC.601 (square HD); tagged RGB/BT.2020 should not propose a bogus
conversion to one of the supported ASS families. Unknown range retains the
limited-range default.
