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
