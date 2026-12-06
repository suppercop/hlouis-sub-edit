# Scope Audit (`docs/PLAN.md` In-Scope Mapping)

Final audit of every bullet in the **In scope** section of `docs/PLAN.md` after Patch 68 (`68a`–`68d`), mapping each item to its implementing crate(s), command/UI entry points, tests, and status (`done` / `partial`).

Native library backends (FFMS2, BestSource, Avisynth, VapourSynth, libass, WASAPI, DirectWrite, Lua 5.1) remain behind provider traits in `app-core` / `media` / `render` and are marked `partial (native backend)`.

## 1. Files

| PLAN.md Item | Crate(s) | Command / UI Entry | Tests | Status | Notes |
| --- | --- | --- | --- | --- | --- |
| Full ASS (Script Info, Styles, Events, Aegisub Project Garbage) | `ass-core`, `document`, `app-core` | `subtitle/new`, `subtitle/open`, `subtitle/save`, `subtitle/save/as` | `ass-core` unit/golden, `document` tests | done | Byte-identical round-trip verified on golden ASS. |
| Embedded Fonts / Graphics (`[Fonts]`, `[Graphics]`) | `ass-core` (`ReplaceAttachments`), `ui-dialogs-extra`, `ui-shell`, `app-core` | `subtitle/attachment` (`File -> Attachment Manager...`) | `ass-core`, `ui-dialogs-extra`, `dialogs_extra_68b` | done | Completed in **68b**: lossless ASS uuencode/uudecode, attach/extract/delete with single-step Undo/Redo. |
| SRT read/write | `ass-core`, `mkv-import`, `ui-dialogs-extra`, `app-core` | `EditorApp::open_file` (`.srt`), `subtitle/export` | `ass-core` srt tests, `dialogs_extra_68c` | done | Read + write + Export dialog wired in **68c**. |
| Read subtitles from MKV (incl. compressed, >32 tracks) | `mkv-subs`, `mkv-import`, `ui-mkv-import`, `app-core` | `subtitle/open/video` (File menu, toolbar) | `mkv-subs`, `mkv-import`, `ui-mkv-import` | done | No 32-track limit; track picker with preview + multi-track mode. |
| Charset detection (BOM, UTF-8, uchardet-like) + choose encoding when unsure | `ass-core` (`charset.rs`), `ui-dialogs-extra` (`encoding.rs`), `app-core` | Auto on `open_file`; `ActiveDialog::ChooseEncoding` when unsure | `ass-core`, `ui-dialogs-extra`, `dialogs_extra_68b` | done | Completed in **68b**: confident BOM/UTF-8/Windows-1258/CJK open directly with status bar readout; low-confidence prompts Choose Encoding (incl. Windows-1258 & VISCII). |
| Autosave + autobackup + crash recovery | `autosave`, `recovery`, `ui-dialogs`, `app-core` | `EditorApp::poll_autosave`, `check_crash_recovery`, Crash Recovery dialog | `autosave`, `recovery`, `app-core` | done | Atomic writes, backup rotation, crash recovery dialog. |
| Project links to audio/video/keyframes/timecodes | `project`, `keyframes`, `ui-shell`, `app-core` | `video/keyframes/*`, `video/timecodes/*` (`Video` menu) | `project`, `keyframes`, `scope_gaps_68d` | done | Keyframes & timecodes load/save/close wired in **68d**. |

## 2. Grid

| PLAN.md Item | Crate(s) | Command / UI Entry | Tests | Status | Notes |
| --- | --- | --- | --- | --- | --- |
| All columns + show/hide columns | `grid-model`, `ui-grid`, `ui-preferences` | Preferences -> Interface, header context menu | `grid-model`, `ui-grid` | done | Classic 3.2.2 defaults (Actor/Margins hidden by default). |
| Multi-select, state colouring, CPS with warning colours, tag display modes, smooth scroll, configurable font size | `grid-model`, `ui-grid`, `settings` | Grid interactions + Preferences | `grid-model`, `ui-grid` | done | Virtualised 200k-line grid, p50 ~204 us. |
| Copy / cut / paste / insert / duplicate / delete / undo / redo / comment | `edit-ops`, `document`, `app-core`, `ui-shell` | `edit/line/*`, `subtitle/insert/*`, `edit/undo`, `edit/redo` | `edit-ops`, `document`, `app-core` | done | Wired via `EditorApp::execute_command`. |
| Paste-over dialog | `edit-ops`, `ui-dialogs-extra` (`paste_over.rs`), `ui-shell`, `app-core` | `edit/line/paste/over` (`Edit -> Paste Lines Over...`) | `edit-ops`, `ui-dialogs-extra`, `dialogs_extra_68b` | done | Completed in **68b**: all 11 field checkboxes + All/None/Times/Text presets + undoable commit. |
| Join (concatenate / keep first / as karaoke) and Split (at cursor, by `\N`, estimate times) | `ass-tools` (`join_split.rs`), `ui-editbox`, `ui-dialogs-extra` (`split_cursor.rs`), `ui-shell`, `app-core` | `edit/line/join/*`, `edit/line/split/*` (`Edit` menu) | `ass-tools`, `ui-dialogs-extra`, `dialogs_extra_68c` | done | Completed in **68c**: all join/split modes wired; uses real edit-box cursor with safe UTF-8/override-block word-boundary fallback. |
| Swap / move | `edit-ops` | `edit/line/*` | `edit-ops` tests | done | Core ops implemented in `edit-ops`. |
| Sort dialog | `edit-ops` (`stable_sort`), `ui-dialogs-extra` (`sort.rs`), `ui-shell`, `app-core` | `subtitle/sort/dialog` (`Subtitle -> Sort Lines...`) | `edit-ops`, `ui-dialogs-extra`, `dialogs_extra_68b` | done | Completed in **68b**: all 6 keys, reverse toggle, all vs selected lines, undoable. |

## 3. Edit Box

| PLAN.md Item | Crate(s) | Command / UI Entry | Tests | Status | Notes |
| --- | --- | --- | --- | --- | --- |
| All fields, syntax highlighting (tags, karaoke, drawings/vector clips), B/I/U/S/font/colour buttons, time vs frame mode, Show Original, `\h` hotkey, Shift+Enter `\n`, style/actor autocomplete, char count, IME, cursor accessor | `edit-box-ops`, `syntax-highlight`, `ui-editbox` | Main workspace Edit Box panel | `edit-box-ops`, `syntax-highlight`, `ui-editbox` | done | `cursor_char_index()` accessor added in **68c**. |

## 4. Audio / Timing

| PLAN.md Item | Crate(s) | Command / UI Entry | Tests | Status | Notes |
| --- | --- | --- | --- | --- | --- |
| Load from file or video, cache, waveform, spectrum, zoom/scroll, selection & markers, commit, play modes, keyframes on audio + snapping, snap to neighbours, inactive lines, lead-in/out, auto-commit/next, auto-scroll, video-position marker, scroll-to-line-start/end, karaoke timing mode | `audio-cache`, `audio-peaks`, `spectrum`, `audio-view`, `timing-controller`, `karaoke-timing`, `ui-audio`, `playback`, `app-core` | Audio menu, toolbar, Audio panel, `audio/*` commands | `audio-peaks`, `spectrum`, `audio-view`, `timing-controller`, `karaoke-timing`, `ui-audio` | done | Pure-Rust `WavAudioProvider` in sandbox; native `cpal`/WASAPI playback behind trait. |
| Playback via `cpal` (WASAPI) | `playback`, `app` | Audio play commands | Native Windows | partial (native backend) | Native audio device output requires Windows WASAPI; trait abstraction tested. |

## 5. Video / Render

| PLAN.md Item | Crate(s) | Command / UI Entry | Tests | Status | Notes |
| --- | --- | --- | --- | --- | --- |
| FFMS2, Avisynth, libass rendering, webm/h264/hevc/opus/eac3 | `ffms2-sys`, `media`, `libass-sys`, `render` | Provider traits in `app-core::media` | `render`, `media` (native) | partial (native backend) | Native libs behind traits; `DummyVideoProvider` & `PlainTextBoxRenderer` in sandbox. |
| Dummy video, seek by frame/time/keyframe/line, play with audio, zoom & aspect ratio, pan/zoom, VFR timecodes, rotated/flipped video, screen colour picker, save/copy frame, save/copy transparent subtitle image | `video-geometry`, `frame-cache`, `frame-tools`, `ui-video`, `playback`, `app-core` | Video menu, Jump To dialog, Video panel | `video-geometry`, `frame-cache`, `frame-tools`, `ui-video` | done | Core video UI and frame tools implemented. |
| Detach video into its own window | `layout`, `ui-shell`, `app-core` | `video/detach` (`Video -> Detach Video`) | `layout`, `scope_gaps_68d` | done | Completed in **68d**: floating detached video window + re-attach on close/toggle. |
| Video details dialog (incl. colour space) | `script-props`, `ui-dialogs-extra` (`video_details.rs`), `ui-shell`, `app-core` | `video/details` (`Video -> Video Details...`) | `ui-dialogs-extra`, `dialogs_extra_68c` | done | Completed in **68c**. |
| YCbCr Matrix handling & mismatch prompt | `script-props`, `ui-dialogs-extra` (`ycbcr_mismatch.rs`), `ui-shell`, `app-core` | `video/ycbcr_check` (`Video -> Check YCbCr Matrix...`) | `script-props`, `ui-dialogs-extra`, `dialogs_extra_68c` | done | Completed in **68c**: detects mismatch and commits undoable `SetScriptInfo` update. |

## 6. Keyframes

| PLAN.md Item | Crate(s) | Command / UI Entry | Tests | Status | Notes |
| --- | --- | --- | --- | --- | --- |
| Load/save/close external keyframe files (XviD, x264/x265, Aegisub) & timecodes | `keyframes`, `ui-shell`, `app-core` | `video/keyframes/open\|save\|close`, `video/timecodes/open\|save\|close` (`Video` menu) | `keyframes`, `scope_gaps_68d` | done | Completed in **68d**: native `rfd` pickers + live playback/audio marker updates. |
| Keyframes from video & SCXvid detection inside app | `scene-detect`, `media` | Background scene detection API | `scene-detect` tests | done | Pure-Rust SCXvid detector with progress/cancel/cache. |

## 7. Styles

| PLAN.md Item | Crate(s) | Command / UI Entry | Tests | Status | Notes |
| --- | --- | --- | --- | --- | --- |
| Styles manager + style storage (`.sty`) + import from another script | `styles-catalog`, `style-editor`, `ui-style-manager`, `ui-shell`, `app-core` | `tool/styles_manager` (`Subtitle` menu, toolbar) | `styles-catalog`, `style-editor`, `ui-style-manager`, `style_manager_integration` | done | Completed in **68a**: real `.sty` disk catalogs, `rfd` script import, Top/Up/Down/Bottom vector icons, Sort, in-use delete warning. |
| Full style editor + live preview through `SubtitleRenderer` + border style 4 / encoding `-1` + rename propagates + colour picker | `style-editor`, `ui-style-manager`, `app-core` | `tool/style_editor` (`Subtitle` menu, toolbar, Edit Box Edit button) | `style-editor`, `ui-style-manager`, `style_manager_integration` | done | Completed in **68a** (preview text rendering enhanced in **68d**). |

## 8. Script Properties & Resample

| PLAN.md Item | Crate(s) | Command / UI Entry | Tests | Status | Notes |
| --- | --- | --- | --- | --- | --- |
| All Script Info fields, PlayRes, LayoutRes, WrapStyle, ScaledBorderAndShadow, YCbCr Matrix, sync prompts, Resample Resolution | `script-props`, `ass-tools` (`resample.rs`), `dialogs-model`, `ui-dialogs`, `app-core` | `subtitle/properties`, `tool/resample`, `video/ycbcr_check` | `script-props`, `ass-tools`, `ui-dialogs`, `dialogs_extra_68c` | done | Properties, Resample, and YCbCr sync prompt all wired. |

## 9. Visual Tools

| PLAN.md Item | Crate(s) | Command / UI Entry | Tests | Status | Notes |
| --- | --- | --- | --- | --- | --- |
| Drag, rotate Z, rotate X/Y, scale, rect clip, vector clip (all modes, hotkeys), cross, configurable colours, Align to Video | `visual-tools`, `align-to-video`, `ui-video` | Video panel visual tool bar & hotkeys | `visual-tools`, `align-to-video`, `ui-video` | done | All 7 visual tools + Align to Video implemented. |

## 10. Tools

| PLAN.md Item | Crate(s) | Command / UI Entry | Tests | Status | Notes |
| --- | --- | --- | --- | --- | --- |
| Find & Replace, Select Lines, Shift Times, Timing Post-Processor, snap to video frame | `ass-tools`, `dialogs-model`, `ui-dialogs`, `app-core` | `edit/find_replace`, `tool/line/select`, `time/shift`, `tool/timing_processor`, `time/snap/*` | `ass-tools`, `dialogs-model`, `ui-dialogs`, `app-core` | done | All wired in menus, toolbar, and `EditorApp`. |
| Export dialog with framerate transform (CFR->CFR & VFR->CFR) and Clean Script Info filter | `ui-dialogs-extra` (`export.rs`), `ui-shell`, `app-core` | `subtitle/export` (`File -> Export Subtitles...`) | `ui-dialogs-extra`, `dialogs_extra_68c` | done | Completed in **68c**: Aegisub Clean Script Info defaults + optional unused-styles/comments + CFR/VFR framerate transform. |

## 11. Karaoke

| PLAN.md Item | Crate(s) | Command / UI Entry | Tests | Status | Notes |
| --- | --- | --- | --- | --- | --- |
| `\k` tags, karaoke audio mode, Karaoke Templater + karaskel + Template Doctor | `karaoke-timing`, `karaskel`, `kara-templater`, `template-doctor`, `ui-audio`, `ui-dialogs`, `app-core` | Audio menu, Automation menu, toolbar | `karaoke-timing`, `karaskel`, `kara-templater`, `template-doctor` | done | Pure-Rust templater + Template Doctor wired. |

## 12. Fonts

| PLAN.md Item | Crate(s) | Command / UI Entry | Tests | Status | Notes |
| --- | --- | --- | --- | --- | --- |
| Check for missing fonts only (through `FontProvider` trait) | `fonts`, `app-core::media::FontProvider`, `ui-dialogs-extra` (`fonts_check.rs`), `ui-shell` | `tool/fonts_collector` (`Subtitle -> Fonts Check...`, toolbar) | `fonts`, `ui-dialogs-extra`, `dialogs_extra_68b` | done | Completed in **68b**: missing fonts only + "Go to line N" navigation. |

## 13. UI

| PLAN.md Item | Crate(s) | Command / UI Entry | Tests | Status | Notes |
| --- | --- | --- | --- | --- | --- |
| Toolbar/menu, preferences, Light/Dark/System/EyeComfort theme, English + Vietnamese, High-DPI, log window, version check, scroll-modifier options | `ui-shell`, `ui-preferences`, `ui-theme`, `theme`, `i18n`, `i18n-catalog`, `log-window`, `version-check`, `settings` | View/Help menus, toolbar, Preferences | `ui-shell`, `ui-preferences`, `ui-theme`, `log-window`, `version-check` | done | All 3 themes + 100%/200% DPI + EN/VI verified. |
| Context hotkey editor in Preferences | `commands`, `ui-preferences` (`hotkeys_editor.rs`), `ui-shell` | `app/options` -> Hotkeys, `app/hotkeys` (`View -> Hotkeys...`) | `commands`, `ui-preferences`, `scope_gaps_68d` | done | Completed in **68d**: per-context bind/update/unbind/reset + conflict indicator. |
| Layout presets | `layout`, `ui-shell` (`layout_presets.rs`) | `View -> Layout Presets`, `app/layout/reset` | `layout`, `scope_gaps_68d` | done | Completed in **68d**: 4 built-in presets + save/apply/delete custom presets. |

## 14. Providers from arch1t3cht Fork

| PLAN.md Item | Crate(s) | Command / UI Entry | Tests | Status | Notes |
| --- | --- | --- | --- | --- | --- |
| BestSource, VapourSynth | `media`, `app-core::media` | Provider traits (`VideoProvider`, `AudioProvider`) | Native Windows | partial (native backend) | Native providers live behind traits; not built in Linux sandbox. |
