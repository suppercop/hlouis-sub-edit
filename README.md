# hlouis-sub-edit

A pure-Rust subtitle editor inspired by Aegisub 3.5.1, built for speed, frame accuracy, modern Windows playback/rendering, and first-class English and Vietnamese (`vi_VN`) workflows.

## Key Features

- **Core Subtitles:** Lossless `.ass` / `.srt` parsing and round-trip serialization, MKV/MKS multi-track subtitle import (beyond 32 tracks), charset detection (incl. UTF-8, UTF-16, Windows-1258, VISCII, CJK) with interactive Choose Encoding prompt, autosave, autobackup, and crash recovery.
- **High-Throughput Editing:** Virtualized 200k-line subtitle grid, live ASS override syntax highlighting, Hunspell spellcheck (`en_US` + `vi_VN`, traditional/modern tone-mark style, personal user dictionary), style manager & live preview, Script Properties, and visual typesetting tools.
- **Audio & Video Timing:** Waveform & FFT spectrum audio view, karaoke timing mode, Shift Times, Timing Post-Processor, Kanji Timer, BestSource/FFMS2 indexed video/audio providers, D3D11VA hardware preview, `libass` rendering, and `cpal` (WASAPI) playback with pitch-preserving variable speed (0.25x–4.0x) and 10-band EQ.
- **Karaoke & Scripting:** `karaskel` + Karaoke Templater powered by vendored PUC Lua 5.1 (`mlua`, with optional `--features luajit`), plus Template Doctor safe diagnostics.
- **Themes & Accessibility:** Classic Light, Dark, and System themes plus Eye Comfort Light/Dark variants; 100% English and Vietnamese UI localization; customizable context hotkeys.

## Building on Windows

1. Install stable Rust (`rust-toolchain.toml`) and MSVC build tools.
2. Fetch and stage pinned native libraries (`FFmpeg n9.1`, `FFMS2`, `libass`, `FreeType`, `FriBidi`, `HarfBuzz`) into `HLOUIS_NATIVE_DIR`:
   ```powershell
   ./scripts/fetch-native.ps1 -OutDir C:\path\to\native
   $env:HLOUIS_NATIVE_DIR = "C:\path\to\native"
   $env:PATH = "$env:HLOUIS_NATIVE_DIR\bin;$env:PATH"
   ```
3. Format, lint, test, and run:
   ```powershell
   cargo fmt --all --check
   cargo clippy --workspace --all-targets -- -D warnings
   cargo test --workspace
   cargo run --release --package hlouis-sub-edit
   ```

## Documentation & Licensing

- Architecture & scope: [`docs/PLAN.md`](docs/PLAN.md), [`docs/scope-audit.md`](docs/scope-audit.md), [`AGENTS.md`](AGENTS.md)
- Licensing: BSD-3-Clause (`LICENSE`); dynamically linked LGPL/MIT/ISC native dependencies are documented in [`docs/THIRD_PARTY.md`](docs/THIRD_PARTY.md) and [`licenses/`](licenses/).
