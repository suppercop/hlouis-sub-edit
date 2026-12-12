//! Frame-accuracy self-check.
//!
//! For every dialogue event we compute the first and last frame it should be visible on using our
//! own timing code (`keyframes::Timecodes` with Aegisub Start/End semantics), then render the
//! boundary frames (first-1, first, last, last+1) with libass at the real frame timestamps and
//! check whether the event's bitmap is present. Any disagreement is reported, so the classic
//! "signs disappear ~40 ms early in players" problem can never happen silently.

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use ass_core::{AssEvent, EventKind, ScriptFile, serialize_ass};
use keyframes::{TimeType, Timecodes};
use render::AssSubRenderer;
use std::fmt;
use std::fmt::Write as _;
use thiserror::Error;

/// Errors that stop the self-check (never a silent "0 events checked").
#[derive(Debug, Error)]
pub enum FrameCheckError {
    #[error("the video has no frames")]
    NoFrames,
    #[error("the script has no dialogue events to check")]
    NoEvents,
    #[error("invalid video dimensions: {0}x{1}")]
    InvalidDimensions(u32, u32),
    #[error("invalid frame timestamps: {0}")]
    Timecodes(#[from] keyframes::KeyframeError),
    #[error("subtitle rendering failed: {0}")]
    Render(#[from] render::RenderError),
    #[error("video error: {0}")]
    Media(#[from] media::MediaError),
    #[error("matroska error: {0}")]
    Mkv(#[from] mkv_subs::MkvError),
    #[error("{0}")]
    NoSubtitleTrack(String),
    #[error("cannot read {path}: {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },
}

/// Which probe disagreed with our timing code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mismatch {
    /// Not visible on the first frame we expect it on (appears late).
    MissingOnFirst,
    /// Visible on the frame before the first expected one (appears early).
    PresentBeforeFirst,
    /// Not visible on the last frame we expect it on (disappears early).
    MissingOnLast,
    /// Still visible on the frame after the last expected one (disappears late).
    PresentAfterLast,
}

impl fmt::Display for Mismatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::MissingOnFirst => "not visible on its first frame (appears late)",
            Self::PresentBeforeFirst => "visible one frame before its first frame (appears early)",
            Self::MissingOnLast => "not visible on its last frame (disappears early)",
            Self::PresentAfterLast => {
                "still visible one frame after its last frame (disappears late)"
            }
        })
    }
}

/// Outcome for a single event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// libass agrees with our timing at every probed boundary.
    Ok,
    /// libass disagrees; see the list.
    Mismatch(Vec<Mismatch>),
    /// The event spans no whole frame (shorter than a frame): no player will ever show it.
    ZeroFrames,
    /// The event starts after the last video frame.
    BeyondVideo,
    /// libass produced no bitmap anywhere in the event (blank text, fully transparent, ...), so
    /// its boundaries cannot be verified.
    NoBitmap,
}

/// Per-event result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventResult {
    /// 0-based index among the script's events (comments included).
    pub index: usize,
    pub start_cs: u32,
    pub end_cs: u32,
    /// First frame our timing code says the event is visible on (0-based).
    pub first_frame: u32,
    /// Last frame our timing code says the event is visible on (inclusive).
    pub last_frame: Option<u32>,
    pub verdict: Verdict,
    pub text_preview: String,
}

/// Full self-check report.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FrameCheckReport {
    pub results: Vec<EventResult>,
    pub frames: usize,
}

impl FrameCheckReport {
    #[must_use]
    pub fn count(&self, pred: impl Fn(&Verdict) -> bool) -> usize {
        self.results.iter().filter(|r| pred(&r.verdict)).count()
    }

    /// Events where libass disagrees with our timing.
    #[must_use]
    pub fn mismatches(&self) -> Vec<&EventResult> {
        self.results
            .iter()
            .filter(|r| matches!(r.verdict, Verdict::Mismatch(_)))
            .collect()
    }

    /// `true` when every verifiable event matched.
    #[must_use]
    pub fn is_clean(&self) -> bool {
        !self
            .results
            .iter()
            .any(|r| matches!(r.verdict, Verdict::Mismatch(_)))
    }

    /// Multi-line human-readable summary (mismatches first, then counts).
    #[must_use]
    pub fn summary(&self, max_lines: usize) -> String {
        let mut out = String::new();
        let mut ok_n = 0usize;
        let mut mism_n = 0usize;
        let mut zero_n = 0usize;
        let mut beyond_n = 0usize;
        let mut nobitmap_n = 0usize;

        for r in &self.results {
            match &r.verdict {
                Verdict::Ok => ok_n += 1,
                Verdict::ZeroFrames => zero_n += 1,
                Verdict::BeyondVideo => beyond_n += 1,
                Verdict::NoBitmap => nobitmap_n += 1,
                Verdict::Mismatch(list) => {
                    if mism_n < max_lines {
                        let _ = write!(
                            out,
                            "MISMATCH event #{} [{}..{} cs] frames {}..{}: ",
                            r.index + 1,
                            r.start_cs,
                            r.end_cs,
                            r.first_frame,
                            r.last_frame.map_or("-".to_owned(), |l| l.to_string()),
                        );
                        for (i, m) in list.iter().enumerate() {
                            if i > 0 {
                                out.push_str("; ");
                            }
                            let _ = write!(out, "{m}");
                        }
                        let _ = writeln!(out, " | {}", r.text_preview);
                    }
                    mism_n += 1;
                }
            }
        }
        if mism_n > max_lines {
            let _ = writeln!(out, "... and {} more mismatches", mism_n - max_lines);
        }
        let _ = writeln!(
            out,
            "checked {} events over {} frames: {ok_n} ok, {mism_n} MISMATCH, {zero_n} shorter than one frame, {beyond_n} beyond video end, {nobitmap_n} without bitmap (unverifiable)",
            self.results.len(),
            self.frames,
        );
        out
    }
}

/// Builds the timing model from decoded frame timestamps. Uses the exact timestamp table (valid
/// for both CFR and VFR).
pub fn timecodes_from_pts(pts_ms: &[i64]) -> Result<Timecodes, FrameCheckError> {
    if pts_ms.is_empty() {
        return Err(FrameCheckError::NoFrames);
    }
    Ok(Timecodes::from_vfr_ms(pts_ms.to_vec())?)
}

/// Pre-serializes the static script header (all sections with `[Events]` cleared) so per-event
/// isolation only appends a single `Dialogue:` line instead of re-serializing the whole script.
fn serialize_empty_events_header(script: &ScriptFile) -> String {
    let mut base = script.clone();
    if let Some(sec) = base.events_section_mut() {
        sec.clear();
        // `write_dialogue_line` always emits the standard 10-column V4+ `Dialogue:` order, so
        // custom SSA / trimmed `[Events]` Format headers must be normalized to match.
        sec.format = ass_core::model::DEFAULT_EVENT_FORMAT
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        sec.raw_format_line = Some(
            "Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text"
                .to_owned(),
        );
    }
    let mut header = serialize_ass(&base);
    if !header.ends_with('\n') {
        header.push('\n');
    }
    header
}

/// Byte size of a `width` x `height` RGBA canvas; errors on zero or overflowing dimensions.
fn rgba_canvas_bytes(width: u32, height: u32) -> Result<usize, FrameCheckError> {
    usize::try_from(width)
        .ok()
        .and_then(|w| usize::try_from(height).ok().and_then(|h| w.checked_mul(h)))
        .and_then(|px| px.checked_mul(4))
        .filter(|&n| n > 0)
        .ok_or(FrameCheckError::InvalidDimensions(width, height))
}

/// Dialogue events of `script` with their index among all events.
fn dialogue_events(script: &ScriptFile) -> Vec<(usize, &AssEvent)> {
    script
        .events()
        .enumerate()
        .filter(|(_, e)| e.kind() == EventKind::Dialogue)
        .collect()
}

#[inline]
fn push_clean_csv(buf: &mut String, s: &str) {
    for ch in s.chars() {
        if !matches!(ch, ',' | '\r' | '\n') {
            buf.push(ch);
        }
    }
}

#[inline]
fn push_clean_ass_text(buf: &mut String, s: &str) {
    let mut chars = s.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                let _ = chars.next();
            }
            buf.push_str(r"\N");
        } else if ch == '\n' {
            buf.push_str(r"\N");
        } else {
            buf.push(ch);
        }
    }
}

/// Appends `ev` to `buf` as a single `Dialogue:` line.
fn write_dialogue_line(buf: &mut String, ev: &AssEvent) {
    let _ = write!(
        buf,
        "Dialogue: {},{},{},",
        ev.layer(),
        ev.start().to_ass_string(),
        ev.end().to_ass_string(),
    );
    push_clean_csv(buf, ev.style());
    buf.push(',');
    push_clean_csv(buf, ev.name());
    let _ = write!(
        buf,
        ",{},{},{},",
        ev.margin_l(),
        ev.margin_r(),
        ev.margin_v(),
    );
    push_clean_csv(buf, ev.effect());
    buf.push(',');
    push_clean_ass_text(buf, ev.text());
    buf.push('\n');
}

/// Appends an unconditionally opaque centered probe event carrying `(ev.layer, ev.start, ev.end,
/// ev.style)` so `[Start, End)` frame-boundary checks never misfire on `\fad` / `\t` / `\move`.
fn write_opaque_probe_line(buf: &mut String, ev: &AssEvent) {
    let _ = write!(
        buf,
        "Dialogue: {},{},{},",
        ev.layer(),
        ev.start().to_ass_string(),
        ev.end().to_ass_string(),
    );
    push_clean_csv(buf, ev.style());
    buf.push_str(
        r",,1,1,1,,{\r\fnArial\fs40\bord0\shad0\frz0\fsp0\an5\alpha&H00&\1a&H00&\3a&H00&\4a&H00&\fscx100\fscy100}X",
    );
    buf.push('\n');
}

fn check_single_event(
    renderer: &mut AssSubRenderer,
    pts_ms: &[i64],
    timecodes: &Timecodes,
    index: usize,
    ev: &AssEvent,
    event_line: &mut String,
) -> Result<EventResult, FrameCheckError> {
    let nframes = pts_ms.len();
    let last_index = u32::try_from(nframes - 1).unwrap_or(u32::MAX);
    let first_pts_ms = pts_ms[0];
    let start_cs = ev.start().as_cs();
    let end_cs = ev.end().as_cs();
    let first = timecodes.time_cs_to_frame(start_cs, TimeType::Start);
    let mut result = EventResult {
        index,
        start_cs,
        end_cs,
        first_frame: first,
        last_frame: None,
        verdict: Verdict::Ok,
        text_preview: ev.text().chars().take(40).collect(),
    };
    if first as usize >= nframes {
        result.verdict = Verdict::BeyondVideo;
        return Ok(result);
    }
    // An event ending at or before the first frame's PTS spans zero frames (Timecodes::End
    // clamps times <= pts_ms[0] to frame 0).
    if end_cs <= start_cs || i64::from(end_cs) * 10 <= first_pts_ms {
        result.verdict = Verdict::ZeroFrames;
        return Ok(result);
    }
    // `End` gives the last frame strictly before the end time; an event that ends before the
    // next frame boundary after its start spans no frame at all.
    let last = timecodes.time_cs_to_frame(end_cs, TimeType::End);
    if last < first {
        result.verdict = Verdict::ZeroFrames;
        return Ok(result);
    }
    let last = last.min(last_index);
    result.last_frame = Some(last);

    event_line.clear();
    write_dialogue_line(event_line, ev);
    renderer.replace_events_raw(event_line)?;
    let present = |r: &mut AssSubRenderer, frame: u32| -> Result<bool, FrameCheckError> {
        let t = pts_ms[frame as usize];
        // ASS timestamps are non-negative; negative video PTS precedes frame 0.
        Ok(t >= 0 && r.has_bitmaps_at(t))
    };

    let on_first = present(renderer, first)?;
    let on_last = if last == first {
        on_first
    } else {
        present(renderer, last)?
    };
    let before_first = first > 0 && present(renderer, first - 1)?;
    let after_last = last < last_index && present(renderer, last + 1)?;
    if !on_first && !on_last && !before_first && !after_last {
        // Probe ONLY actual frame `pts_ms` timestamps in `first..=last`: when `last - first <= 1`,
        // every frame in `first..=last` was already checked above, so never synthesize a
        // between-frame `mid_ms` timestamp that no video frame actually displays.
        let on_mid = last - first > 1 && present(renderer, first + (last - first) / 2)?;
        if !on_mid {
            result.verdict = Verdict::NoBitmap;
            return Ok(result);
        }
    }

    let (eff_on_first, eff_before_first, eff_on_last, eff_after_last) =
        if on_first && on_last && !before_first && !after_last {
            (true, false, true, false)
        } else {
            event_line.clear();
            write_opaque_probe_line(event_line, ev);
            renderer.replace_events_raw(event_line)?;
            let pf = present(renderer, first)?;
            let pl = if last == first {
                pf
            } else {
                present(renderer, last)?
            };
            let pb = first > 0 && present(renderer, first - 1)?;
            let pa = last < last_index && present(renderer, last + 1)?;
            (pf, pb, pl, pa)
        };

    let mut bad = Vec::new();
    if !eff_on_first {
        bad.push(Mismatch::MissingOnFirst);
    }
    if eff_before_first {
        bad.push(Mismatch::PresentBeforeFirst);
    }
    if !eff_on_last {
        bad.push(Mismatch::MissingOnLast);
    }
    if eff_after_last {
        bad.push(Mismatch::PresentAfterLast);
    }
    if !bad.is_empty() {
        result.verdict = Verdict::Mismatch(bad);
    }
    Ok(result)
}

/// Runs the self-check against the frame timestamps `pts_ms` of a `width`x`height` video.
pub fn check_script(
    script: &ScriptFile,
    pts_ms: &[i64],
    timecodes: &Timecodes,
    width: u32,
    height: u32,
) -> Result<FrameCheckReport, FrameCheckError> {
    if pts_ms.is_empty() {
        return Err(FrameCheckError::NoFrames);
    }
    let _canvas_bytes = rgba_canvas_bytes(width, height)?;
    let events = dialogue_events(script);
    if events.is_empty() {
        return Err(FrameCheckError::NoEvents);
    }

    let ass_buf = serialize_empty_events_header(script);
    let mut renderer = AssSubRenderer::new(width, height)?;
    renderer.load_ass_memory(&ass_buf)?;
    let mut event_line = String::with_capacity(256);
    let mut results = Vec::with_capacity(events.len());
    for (index, ev) in events {
        results.push(check_single_event(
            &mut renderer,
            pts_ms,
            timecodes,
            index,
            ev,
            &mut event_line,
        )?);
    }
    Ok(FrameCheckReport {
        results,
        frames: pts_ms.len(),
    })
}

fn check_script_with_video(
    video: &std::path::Path,
    script: &ScriptFile,
) -> Result<FrameCheckReport, FrameCheckError> {
    if !script.events().any(|e| e.kind() == EventKind::Dialogue) {
        return Err(FrameCheckError::NoEvents);
    }
    let cancel = std::sync::atomic::AtomicBool::new(false);
    let vid = media::FfmsVideo::open_with_progress(video, &cancel, |_, _| {})?;
    let info = vid.info();
    let tc = timecodes_from_pts(&info.frame_pts_ms)?;
    check_script(script, &info.frame_pts_ms, &tc, info.width, info.height)
}

/// Opens `video` with FFMS2, parses `ass_path` and runs [`check_script`] using the video's real
/// frame timestamps and dimensions.
pub fn check_files(
    video: &std::path::Path,
    ass_path: &std::path::Path,
) -> Result<FrameCheckReport, FrameCheckError> {
    let bytes = std::fs::read(ass_path).map_err(|source| FrameCheckError::Io {
        path: ass_path.display().to_string(),
        source,
    })?;
    let (outcome, _) = ass_core::parse_ass_bytes(&bytes);
    check_script_with_video(video, &outcome.value)
}

/// Like [`check_files`] but takes the script from a subtitle track of a Matroska file
/// (`track = None` picks the first text subtitle track).
pub fn check_embedded_track(
    video: &std::path::Path,
    mkv: &std::path::Path,
    track: Option<u64>,
) -> Result<FrameCheckReport, FrameCheckError> {
    let open = |path: &std::path::Path| {
        std::fs::File::open(path)
            .map(std::io::BufReader::new)
            .map_err(|source| FrameCheckError::Io {
                path: path.display().to_string(),
                source,
            })
    };
    let tracks = mkv_subs::list_tracks(open(mkv)?)?;
    let chosen = tracks
        .iter()
        .find(|t| {
            t.track_type == mkv_subs::TrackType::Subtitle
                && track.is_none_or(|n| t.number == n)
                && !matches!(
                    t.subtitle_codec,
                    mkv_subs::SubtitleCodec::UnsupportedImage(_)
                        | mkv_subs::SubtitleCodec::Other(_)
                )
        })
        .ok_or_else(|| {
            FrameCheckError::NoSubtitleTrack(format!(
                "no usable text subtitle track{} in {}",
                track.map_or(String::new(), |n| format!(" #{n}")),
                mkv.display()
            ))
        })?;
    let mut extracted = mkv_subs::extract_tracks(open(mkv)?, &[chosen.number], None, |_, _| {})?;
    let script = extracted
        .remove(&chosen.number)
        .ok_or_else(|| FrameCheckError::NoSubtitleTrack("extraction returned no track".to_owned()))?
        .script;
    check_script_with_video(video, &script)
}
