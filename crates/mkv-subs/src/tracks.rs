//! Matroska track metadata, `SeekHead`, `Info`, `Tracks`, and `Cues` parsing with no track-count limit.

use crate::MkvError;
use crate::ebml::{EbmlReader, ElementHeader, id, is_segment_top_level_id};
use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek};
use std::sync::atomic::{AtomicBool, Ordering};

/// High-level Matroska track type (`TrackType` element `0x83`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackType {
    Video,
    Audio,
    Subtitle,
    Other(u64),
}

impl TrackType {
    #[must_use]
    pub(crate) const fn from_raw(raw: u64) -> Self {
        match raw {
            1 => Self::Video,
            2 => Self::Audio,
            17 => Self::Subtitle,
            other => Self::Other(other),
        }
    }
}

/// Classification of subtitle codecs found in Matroska tracks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubtitleCodec {
    /// `S_TEXT/ASS`
    Ass,
    /// `S_TEXT/SSA`
    Ssa,
    /// `S_TEXT/UTF8` (`SubRip` / SRT)
    Srt,
    /// `S_TEXT/WEBVTT`
    WebVtt,
    /// Image-based subtitle formats (`S_HDMV/PGS`, `S_VOBSUB`, `S_DVBSUB`, `S_HDMV/TEXTST`).
    UnsupportedImage(String),
    /// Non-subtitle or unrecognized codec ID.
    Other(String),
}

impl SubtitleCodec {
    /// Classifies a Matroska `CodecID` string.
    #[must_use]
    pub fn from_codec_id(codec_id: &str) -> Self {
        match codec_id {
            "S_TEXT/ASS" | "S_ASS" => Self::Ass,
            "S_TEXT/SSA" | "S_SSA" => Self::Ssa,
            "S_TEXT/UTF8" | "S_TEXT/ASCII" => Self::Srt,
            "S_TEXT/WEBVTT"
            | "D_WEBVTT/SUBTITLES"
            | "D_WEBVTT/CAPTIONS"
            | "D_WEBVTT/DESCRIPTIONS"
            | "D_WEBVTT/METADATA" => Self::WebVtt,
            "S_HDMV/PGS" | "S_VOBSUB" | "S_DVBSUB" | "S_HDMV/TEXTST" => {
                Self::UnsupportedImage(codec_id.to_owned())
            }
            other if other.starts_with("S_VOBSUB") || other.starts_with("S_HDMV/") => {
                Self::UnsupportedImage(other.to_owned())
            }
            other => Self::Other(other.to_owned()),
        }
    }

    /// Returns `true` if this codec is a supported text subtitle format.
    #[must_use]
    pub const fn is_supported_text(&self) -> bool {
        matches!(self, Self::Ass | Self::Ssa | Self::Srt | Self::WebVtt)
    }
}

/// Matroska `ContentEncoding` algorithm (`ContentCompAlgo` `0x4254` or `ContentEncodingType`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompressionAlgo {
    /// Algorithm 0: zlib deflate.
    Zlib,
    /// Algorithm 3: header stripping (prepend `settings` bytes to every frame).
    HeaderStripping(Vec<u8>),
    /// Matroska track encryption (`ContentEncodingType == 1`), not supported for text extraction.
    Encrypted,
    /// Unsupported compression algorithm or encoding type ID.
    Unsupported(u64),
}

/// Parsed `ContentEncoding` transform entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContentEncodingInfo {
    pub order: u64,
    pub scope: u64,
    pub algo: CompressionAlgo,
}

/// Complete metadata for a single Matroska track (supports arbitrary track counts > 32).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackInfo {
    pub number: u64,
    pub track_type: TrackType,
    pub codec_id: String,
    pub subtitle_codec: SubtitleCodec,
    pub language: Option<String>,
    pub language_bcp47: Option<String>,
    pub name: Option<String>,
    pub is_default: bool,
    pub is_forced: bool,
    pub codec_private: Option<Vec<u8>>,
    pub encodings: Vec<ContentEncodingInfo>,
}

impl TrackInfo {
    /// Returns the preferred language tag (`LanguageBCP47` if present, otherwise ISO 639-2 `Language`).
    #[inline]
    #[must_use]
    pub fn display_language(&self) -> Option<&str> {
        self.language_bcp47.as_deref().or(self.language.as_deref())
    }

    /// Returns `true` when every declared content encoding can be decoded cleanly (no encryption or
    /// unsupported algorithms).
    #[inline]
    #[must_use]
    pub fn has_supported_encoding(&self) -> bool {
        !self.encodings.iter().any(|enc| {
            matches!(
                enc.algo,
                CompressionAlgo::Encrypted | CompressionAlgo::Unsupported(_)
            )
        })
    }

    /// Returns `true` when this track is a supported, unencrypted subtitle track that can be
    /// imported.
    #[inline]
    #[must_use]
    pub fn is_importable_subtitle(&self) -> bool {
        self.track_type == TrackType::Subtitle
            && self.subtitle_codec.is_supported_text()
            && self.has_supported_encoding()
    }
}

/// Metadata span for a chained Matroska `Segment`.
#[derive(Debug, Clone)]
pub(crate) struct SegmentSpan {
    pub data_start: u64,
    pub end: u64,
    pub timestamp_scale_ns: u64,
    pub first_cluster_pos: Option<u64>,
    pub tracks: Vec<TrackInfo>,
    pub encrypted_tracks: HashSet<u64>,
    pub default_durations_ns: HashMap<u64, u64>,
}

/// Parsed Matroska container metadata (`Info`, `Tracks`, `Cues`, and Segment layout).
#[derive(Debug, Clone)]
pub(crate) struct MkvMetadata {
    pub segment_data_start: u64,
    pub segment_end: u64,
    pub timestamp_scale_ns: u64,
    /// Deduplicated track list exposed to `list_tracks` (prefers subtitle definitions on reused IDs).
    pub tracks: Vec<TrackInfo>,
    /// Tracks belonging specifically to the primary (first) Segment when chained segments override `tracks`.
    primary_tracks_override: Option<Vec<TrackInfo>>,
    /// Cluster byte offsets (absolute file offsets) indexed by track number from `Cues`.
    pub cue_clusters_by_track: HashMap<u64, Vec<u64>>,
    /// First cluster offset encountered during initial scan, if any.
    pub first_cluster_pos: Option<u64>,
    /// Track numbers in the primary segment that have `ContentEncodingType == 1` (encryption).
    pub encrypted_tracks: HashSet<u64>,
    /// `DefaultDuration` in nanoseconds per track number in the primary segment, when specified.
    pub default_durations_ns: HashMap<u64, u64>,
    /// Additional chained `Segment`s after the primary segment, if any.
    pub extra_segments: Vec<SegmentSpan>,
}

impl MkvMetadata {
    #[inline]
    pub(crate) fn primary_tracks(&self) -> &[TrackInfo] {
        self.primary_tracks_override
            .as_deref()
            .unwrap_or(&self.tracks)
    }

    #[inline]
    pub(crate) fn primary_track_matches(&self, num: u64, track_type: TrackType) -> bool {
        self.primary_tracks_override.as_ref().is_none_or(|pt| {
            pt.iter()
                .any(|t| t.number == num && t.track_type == track_type)
        })
    }
}

/// Lists all tracks in a Matroska stream with no track-count limit.
///
/// # Errors
/// Returns [`MkvError`] if the Matroska container header or Tracks element is malformed.
pub fn list_tracks<R: Read + Seek>(reader: R) -> Result<Vec<TrackInfo>, MkvError> {
    list_tracks_cancellable(reader, None)
}

/// Lists all tracks in a Matroska stream while polling cooperative `cancel` during EBML scans.
///
/// # Errors
/// Returns [`MkvError::Cancelled`] if cancelled, or [`MkvError`] if EBML metadata is malformed.
pub fn list_tracks_cancellable<R: Read + Seek>(
    reader: R,
    cancel: Option<&AtomicBool>,
) -> Result<Vec<TrackInfo>, MkvError> {
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Err(MkvError::Cancelled);
    }
    let mut ebml = EbmlReader::new(reader)?;
    let meta = read_metadata(&mut ebml, false, true, cancel)?;
    Ok(meta.tracks)
}

/// Reads `Info`, `Tracks`, and optionally `Cues` using `SeekHead` (including chained `SeekHead`s)
/// when available, falling back to scanning top-level Segment elements up to the first `Cluster`.
#[allow(clippy::too_many_lines)]
pub(crate) fn read_metadata<R: Read + Seek>(
    reader: &mut EbmlReader<R>,
    load_cues: bool,
    stop_at_cluster_when_ready: bool,
    cancel: Option<&AtomicBool>,
) -> Result<MkvMetadata, MkvError> {
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Err(MkvError::Cancelled);
    }
    reader.seek_to(reader.start_pos())?;
    let file_len = reader.len();

    // 1. Verify EBML header.
    let ebml_hdr = reader
        .read_header(file_len)?
        .ok_or_else(|| MkvError::InvalidFormat("empty file".to_owned()))?;
    if ebml_hdr.id != id::EBML {
        return Err(MkvError::InvalidFormat(format!(
            "expected EBML header 0x1A45DFA3, got 0x{:X}",
            ebml_hdr.id
        )));
    }
    if let Some(size) = ebml_hdr.size {
        reader.skip(size)?;
    }

    // 2. Locate first Segment element.
    let mut segment_hdr = None;
    while let Some(hdr) = reader.read_header(file_len)? {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err(MkvError::Cancelled);
        }
        if hdr.id == id::SEGMENT {
            segment_hdr = Some(hdr);
            break;
        }
        if let Some(size) = hdr.size {
            reader.skip(size)?;
        } else {
            break;
        }
    }
    let seg = segment_hdr
        .ok_or_else(|| MkvError::InvalidFormat("missing Matroska Segment element".to_owned()))?;

    let mut tracks: Vec<TrackInfo> = Vec::new();
    let mut cue_clusters_by_track: HashMap<u64, Vec<u64>> = HashMap::new();
    let mut encrypted_tracks: HashSet<u64> = HashSet::new();
    let mut default_durations_ns: HashMap<u64, u64> = HashMap::new();

    let primary = parse_single_segment_metadata(
        reader,
        seg.data_pos,
        seg.end_pos().map_or(file_len, |e| e.min(file_len)),
        seg.size.is_none(),
        load_cues,
        stop_at_cluster_when_ready,
        cancel,
        &mut tracks,
        &mut cue_clusters_by_track,
        &mut encrypted_tracks,
        &mut default_durations_ns,
    )?;

    let mut primary_tracks_override: Option<Vec<TrackInfo>> = None;

    // Check for chained Segments after the primary Segment (skipped with 0 allocations on single-segment MKVs).
    let mut extra_segments = Vec::new();
    let mut next_pos = primary.actual_end;
    while next_pos < file_len {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err(MkvError::Cancelled);
        }
        reader.seek_to(next_pos)?;
        let Some(hdr) = reader.read_header(file_len)? else {
            break;
        };
        if hdr.id == id::EBML {
            if let Some(sz) = hdr.size {
                reader.skip(sz)?;
                next_pos = reader.pos();
                continue;
            }
            break;
        }
        if hdr.id == id::SEGMENT {
            if primary_tracks_override.is_none() {
                primary_tracks_override = Some(tracks.clone());
            }
            let mut seg_tracks = Vec::new();
            let mut seg_encrypted = HashSet::new();
            let mut seg_default_durations = HashMap::new();
            let mut seg_cues = HashMap::new();
            let span = parse_single_segment_metadata(
                reader,
                hdr.data_pos,
                hdr.end_pos().map_or(file_len, |e| e.min(file_len)),
                hdr.size.is_none(),
                load_cues,
                stop_at_cluster_when_ready,
                cancel,
                &mut seg_tracks,
                &mut seg_cues,
                &mut seg_encrypted,
                &mut seg_default_durations,
            )?;
            for (tnum, list) in seg_cues {
                cue_clusters_by_track.entry(tnum).or_default().extend(list);
            }
            for t in &seg_tracks {
                if let Some(existing_pos) = tracks
                    .iter()
                    .position(|existing| existing.number == t.number)
                {
                    if tracks[existing_pos].track_type != TrackType::Subtitle
                        && t.track_type == TrackType::Subtitle
                    {
                        tracks[existing_pos] = t.clone();
                    }
                } else {
                    tracks.push(t.clone());
                }
            }
            extra_segments.push(SegmentSpan {
                data_start: hdr.data_pos,
                end: span.actual_end,
                timestamp_scale_ns: span.timestamp_scale_ns,
                first_cluster_pos: span.first_cluster_pos,
                tracks: seg_tracks,
                encrypted_tracks: seg_encrypted,
                default_durations_ns: seg_default_durations,
            });
            next_pos = span.actual_end;
        } else if let Some(sz) = hdr.size {
            reader.skip(sz)?;
            next_pos = reader.pos();
        } else {
            break;
        }
    }

    // Deduplicate cue cluster offsets non-adjacently.
    for list in cue_clusters_by_track.values_mut() {
        list.sort_unstable();
        list.dedup();
    }

    Ok(MkvMetadata {
        segment_data_start: seg.data_pos,
        segment_end: primary.actual_end,
        timestamp_scale_ns: primary.timestamp_scale_ns,
        tracks,
        primary_tracks_override,
        cue_clusters_by_track,
        first_cluster_pos: primary.first_cluster_pos,
        encrypted_tracks,
        default_durations_ns,
        extra_segments,
    })
}

struct ParsedSegmentMeta {
    actual_end: u64,
    timestamp_scale_ns: u64,
    first_cluster_pos: Option<u64>,
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn parse_single_segment_metadata<R: Read + Seek>(
    reader: &mut EbmlReader<R>,
    segment_data_start: u64,
    segment_end: u64,
    segment_unknown_size: bool,
    load_cues: bool,
    stop_at_cluster_when_ready: bool,
    cancel: Option<&AtomicBool>,
    tracks: &mut Vec<TrackInfo>,
    cue_clusters_by_track: &mut HashMap<u64, Vec<u64>>,
    encrypted_tracks: &mut HashSet<u64>,
    default_durations_ns: &mut HashMap<u64, u64>,
) -> Result<ParsedSegmentMeta, MkvError> {
    let mut timestamp_scale_ns = 1_000_000u64;
    let mut first_cluster_pos: Option<u64> = None;
    let mut actual_end = segment_end;

    let mut seek_targets: HashMap<u32, u64> = HashMap::new();
    let mut secondary_seek_heads: Vec<u64> = Vec::new();
    let mut visited_seek_heads: HashSet<u64> = HashSet::new();
    let mut saw_info = false;
    let mut saw_tracks = false;
    let mut saw_cues = false;

    reader.seek_to(segment_data_start)?;

    // 3. Scan top-level Segment children until first Cluster (collecting SeekHead, Info, Tracks).
    while let Some(hdr) = reader.read_header(segment_end)? {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err(MkvError::Cancelled);
        }
        if segment_unknown_size && matches!(hdr.id, id::EBML | id::SEGMENT) {
            actual_end = hdr.header_pos;
            reader.seek_to(hdr.header_pos)?;
            break;
        }
        match hdr.id {
            id::SEEK_HEAD => {
                visited_seek_heads.insert(hdr.header_pos);
                let end = hdr.end_pos().map_or(segment_end, |e| e.min(segment_end));
                parse_seek_head(
                    reader,
                    end,
                    hdr.size.is_none(),
                    segment_data_start,
                    &mut seek_targets,
                    &mut secondary_seek_heads,
                )?;
                if hdr.size.is_some() {
                    reader.seek_to(end)?;
                }
            }
            id::INFO => {
                let end = hdr.end_pos().map_or(segment_end, |e| e.min(segment_end));
                if let Some(scale) = parse_info(reader, end, hdr.size.is_none())? {
                    timestamp_scale_ns = scale;
                }
                saw_info = true;
                if hdr.size.is_some() {
                    reader.seek_to(end)?;
                }
            }
            id::TRACKS => {
                let end = hdr.end_pos().map_or(segment_end, |e| e.min(segment_end));
                parse_tracks(
                    reader,
                    end,
                    hdr.size.is_none(),
                    tracks,
                    encrypted_tracks,
                    default_durations_ns,
                )?;
                saw_tracks = true;
                if hdr.size.is_some() {
                    reader.seek_to(end)?;
                }
            }
            id::CUES => {
                let end = hdr.end_pos().map_or(segment_end, |e| e.min(segment_end));
                if load_cues {
                    parse_cues(
                        reader,
                        end,
                        hdr.size.is_none(),
                        segment_data_start,
                        cue_clusters_by_track,
                    )?;
                    saw_cues = true;
                }
                if hdr.size.is_some() {
                    reader.seek_to(end)?;
                } else if !load_cues {
                    skip_unknown_size_element(reader, segment_end)?;
                }
            }
            id::CLUSTER => {
                if first_cluster_pos.is_none() {
                    first_cluster_pos = Some(hdr.header_pos);
                }
                if !segment_unknown_size || (stop_at_cluster_when_ready && saw_info && saw_tracks) {
                    break;
                }
                checked_skip_bounded(reader, &hdr, segment_end)?;
            }
            _ => {
                checked_skip_bounded(reader, &hdr, segment_end)?;
            }
        }
    }

    // 4. Follow secondary/chained SeekHead pointers (capped at 16 to avoid cycles).
    let mut sh_idx = 0usize;
    while sh_idx < secondary_seek_heads.len() && visited_seek_heads.len() < 16 {
        let pos = secondary_seek_heads[sh_idx];
        sh_idx += 1;
        if pos >= actual_end || !visited_seek_heads.insert(pos) {
            continue;
        }
        reader.seek_to(pos)?;
        if let Some(hdr) = reader.read_header(actual_end)?
            && hdr.id == id::SEEK_HEAD
        {
            let end = hdr.end_pos().map_or(actual_end, |e| e.min(actual_end));
            parse_seek_head(
                reader,
                end,
                hdr.size.is_none(),
                segment_data_start,
                &mut seek_targets,
                &mut secondary_seek_heads,
            )?;
        }
    }

    // 5. Follow SeekHead pointers for any metadata located after Clusters (e.g. Cues or late Tracks).
    if !saw_info
        && let Some(&pos) = seek_targets.get(&id::INFO)
        && pos < actual_end
    {
        reader.seek_to(pos)?;
        if let Some(hdr) = reader.read_header(actual_end)?
            && hdr.id == id::INFO
        {
            let end = hdr.end_pos().map_or(actual_end, |e| e.min(actual_end));
            if let Some(scale) = parse_info(reader, end, hdr.size.is_none())? {
                timestamp_scale_ns = scale;
            }
        }
    }
    if !saw_tracks
        && let Some(&pos) = seek_targets.get(&id::TRACKS)
        && pos < actual_end
    {
        reader.seek_to(pos)?;
        if let Some(hdr) = reader.read_header(actual_end)?
            && hdr.id == id::TRACKS
        {
            let end = hdr.end_pos().map_or(actual_end, |e| e.min(actual_end));
            parse_tracks(
                reader,
                end,
                hdr.size.is_none(),
                tracks,
                encrypted_tracks,
                default_durations_ns,
            )?;
        }
    }
    if load_cues
        && !saw_cues
        && let Some(&pos) = seek_targets.get(&id::CUES)
        && pos < actual_end
    {
        reader.seek_to(pos)?;
        if let Some(hdr) = reader.read_header(actual_end)?
            && hdr.id == id::CUES
        {
            let end = hdr.end_pos().map_or(actual_end, |e| e.min(actual_end));
            parse_cues(
                reader,
                end,
                hdr.size.is_none(),
                segment_data_start,
                cue_clusters_by_track,
            )?;
        }
    }

    Ok(ParsedSegmentMeta {
        actual_end,
        timestamp_scale_ns,
        first_cluster_pos,
    })
}

/// Skips an EBML element while enforcing `hdr.data_pos + sz <= limit` (or delegating unknown-size
/// elements to [`skip_unknown_size_element`]).
pub(crate) fn checked_skip_bounded<R: Read + Seek>(
    reader: &mut EbmlReader<R>,
    hdr: &ElementHeader,
    limit: u64,
) -> Result<(), MkvError> {
    match hdr.size {
        Some(sz) => {
            if hdr.data_pos.checked_add(sz).is_none_or(|e| e > limit) {
                return Err(MkvError::MalformedEbml(format!(
                    "EBML element 0x{:X} at offset {} (size {sz}) exceeds container limit {limit}",
                    hdr.id, hdr.header_pos
                )));
            }
            reader.skip(sz)
        }
        None => skip_unknown_size_element(reader, limit),
    }
}

/// Skips an unknown-size non-Cluster Segment child by scanning until the next top-level Segment ID.
pub(crate) fn skip_unknown_size_element<R: Read + Seek>(
    reader: &mut EbmlReader<R>,
    limit: u64,
) -> Result<(), MkvError> {
    while let Some(hdr) = reader.read_header(limit)? {
        if is_segment_top_level_id(hdr.id) {
            reader.seek_to(hdr.header_pos)?;
            break;
        }
        let Some(sz) = hdr.size else {
            return Err(MkvError::MalformedEbml(format!(
                "nested unknown-size element 0x{:X} at offset {} inside skipped container",
                hdr.id, hdr.header_pos
            )));
        };
        if hdr.data_pos.checked_add(sz).is_none_or(|e| e > limit) {
            return Err(MkvError::MalformedEbml(format!(
                "EBML element 0x{:X} at offset {} (size {sz}) exceeds container limit {limit}",
                hdr.id, hdr.header_pos
            )));
        }
        reader.skip(sz)?;
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum EbmlParent {
    SeekHead,
    Seek,
    Info,
    Tracks,
    TrackEntry,
    ContentEncodings,
    ContentEncoding,
    ContentCompression,
    Cues,
    CuePoint,
    CueTrackPositions,
}

impl EbmlParent {
    const fn name(self) -> &'static str {
        match self {
            Self::SeekHead => "SeekHead",
            Self::Seek => "Seek",
            Self::Info => "Info",
            Self::Tracks => "Tracks",
            Self::TrackEntry => "TrackEntry",
            Self::ContentEncodings => "ContentEncodings",
            Self::ContentEncoding => "ContentEncoding",
            Self::ContentCompression => "ContentCompression",
            Self::Cues => "Cues",
            Self::CuePoint => "CuePoint",
            Self::CueTrackPositions => "CueTrackPositions",
        }
    }
}

#[cold]
#[inline(never)]
fn malformed_child_bounds(hdr: &ElementHeader, parent_end: u64, parent: EbmlParent) -> MkvError {
    let parent_name = parent.name();
    let id = hdr.id;
    let header_pos = hdr.header_pos;
    let Some(sz) = hdr.size else {
        return MkvError::MalformedEbml(format!(
            "unknown-size child element 0x{id:X} inside {parent_name} at offset {header_pos}"
        ));
    };
    let Some(elem_end) = hdr.data_pos.checked_add(sz) else {
        return MkvError::MalformedEbml(format!(
            "child element 0x{id:X} inside {parent_name} at offset {header_pos} overflows u64 bounds"
        ));
    };
    MkvError::MalformedEbml(format!(
        "child element 0x{id:X} inside {parent_name} at offset {header_pos} (end {elem_end}) exceeds parent end {parent_end}"
    ))
}

#[allow(clippy::inline_always)]
#[inline(always)]
fn checked_child_bounds(
    hdr: &ElementHeader,
    parent_end: u64,
    parent: EbmlParent,
) -> Result<(u64, u64), MkvError> {
    if let Some(sz) = hdr.size
        && let Some(elem_end) = hdr.data_pos.checked_add(sz)
        && elem_end <= parent_end
    {
        return Ok((sz, elem_end));
    }
    Err(malformed_child_bounds(hdr, parent_end, parent))
}

fn parse_seek_head<R: Read + Seek>(
    reader: &mut EbmlReader<R>,
    end: u64,
    unknown_size: bool,
    segment_data_start: u64,
    out: &mut HashMap<u32, u64>,
    secondary_seek_heads: &mut Vec<u64>,
) -> Result<(), MkvError> {
    while let Some(hdr) = reader.read_header(end)? {
        if unknown_size && is_segment_top_level_id(hdr.id) {
            reader.seek_to(hdr.header_pos)?;
            break;
        }
        let (_, elem_end) = checked_child_bounds(&hdr, end, EbmlParent::SeekHead)?;
        if hdr.id == id::SEEK {
            let mut target_id: Option<u32> = None;
            let mut rel_pos: Option<u64> = None;
            while let Some(sub) = reader.read_header(elem_end)? {
                let (sz, sub_end) = checked_child_bounds(&sub, elem_end, EbmlParent::Seek)?;
                match sub.id {
                    id::SEEK_ID => {
                        if sz <= 4 {
                            let v = reader.read_uint(sz)?;
                            target_id = u32::try_from(v).ok();
                        }
                    }
                    id::SEEK_POSITION => {
                        rel_pos = Some(reader.read_uint(sz)?);
                    }
                    _ => {}
                }
                reader.seek_to(sub_end)?;
            }
            if let (Some(tid), Some(rp)) = (target_id, rel_pos)
                && let Some(abs) = segment_data_start.checked_add(rp)
            {
                if tid == id::SEEK_HEAD {
                    secondary_seek_heads.push(abs);
                } else {
                    out.entry(tid).or_insert(abs);
                }
            }
        }
        reader.seek_to(elem_end)?;
    }
    Ok(())
}

fn parse_info<R: Read + Seek>(
    reader: &mut EbmlReader<R>,
    end: u64,
    unknown_size: bool,
) -> Result<Option<u64>, MkvError> {
    let mut scale = None;
    while let Some(hdr) = reader.read_header(end)? {
        if unknown_size && is_segment_top_level_id(hdr.id) {
            reader.seek_to(hdr.header_pos)?;
            break;
        }
        let (sz, elem_end) = checked_child_bounds(&hdr, end, EbmlParent::Info)?;
        if hdr.id == id::TIMESTAMP_SCALE {
            let v = reader.read_uint(sz)?;
            if v == 0 {
                return Err(MkvError::InvalidFormat(
                    "Matroska TimestampScale must be non-zero".to_owned(),
                ));
            }
            scale = Some(v);
        }
        reader.seek_to(elem_end)?;
    }
    Ok(scale)
}

fn parse_tracks<R: Read + Seek>(
    reader: &mut EbmlReader<R>,
    end: u64,
    unknown_size: bool,
    tracks: &mut Vec<TrackInfo>,
    encrypted_tracks: &mut HashSet<u64>,
    default_durations_ns: &mut HashMap<u64, u64>,
) -> Result<(), MkvError> {
    if !unknown_size {
        let est = usize::try_from(end.saturating_sub(reader.pos()) / 32)
            .unwrap_or(64)
            .clamp(4, 128);
        tracks.reserve(est);
    }
    while let Some(hdr) = reader.read_header(end)? {
        if unknown_size && is_segment_top_level_id(hdr.id) {
            reader.seek_to(hdr.header_pos)?;
            break;
        }
        let (_, elem_end) = checked_child_bounds(&hdr, end, EbmlParent::Tracks)?;
        if hdr.id == id::TRACK_ENTRY
            && let Some((track, is_encrypted, default_dur)) = parse_track_entry(reader, elem_end)?
        {
            if is_encrypted {
                encrypted_tracks.insert(track.number);
            }
            if let Some(dur) = default_dur {
                default_durations_ns.insert(track.number, dur);
            }
            tracks.push(track);
        }
        reader.seek_to(elem_end)?;
    }
    Ok(())
}

#[allow(clippy::too_many_lines)]
fn parse_track_entry<R: Read + Seek>(
    reader: &mut EbmlReader<R>,
    end: u64,
) -> Result<Option<(TrackInfo, bool, Option<u64>)>, MkvError> {
    let mut number: Option<u64> = None;
    let mut track_type = TrackType::Other(0);
    let mut codec_id = String::new();
    let mut language: Option<String> = None;
    let mut language_bcp47: Option<String> = None;
    let mut name: Option<String> = None;
    let mut is_default = true; // Matroska spec default for FlagDefault is 1.
    let mut is_forced = false;
    let mut default_duration_ns: Option<u64> = None;
    let mut codec_private: Option<Vec<u8>> = None;
    let mut encodings: Vec<ContentEncodingInfo> = Vec::new();
    let mut is_encrypted = false;

    while let Some(hdr) = reader.read_header(end)? {
        let (sz, elem_end) = checked_child_bounds(&hdr, end, EbmlParent::TrackEntry)?;
        match hdr.id {
            id::TRACK_NUMBER => {
                number = Some(reader.read_uint(sz)?);
            }
            id::TRACK_TYPE => {
                track_type = TrackType::from_raw(reader.read_uint(sz)?);
            }
            id::FLAG_DEFAULT => {
                is_default = reader.read_uint(sz)? != 0;
            }
            id::FLAG_FORCED => {
                is_forced = reader.read_uint(sz)? != 0;
            }
            id::DEFAULT_DURATION => {
                let dur = reader.read_uint(sz)?;
                if dur > 0 {
                    default_duration_ns = Some(dur);
                }
            }
            id::NAME => {
                name = Some(reader.read_string(sz)?);
            }
            id::LANGUAGE => {
                language = Some(reader.read_string(sz)?);
            }
            id::LANGUAGE_BCP47 => {
                language_bcp47 = Some(reader.read_string(sz)?);
            }
            id::CODEC_ID => {
                codec_id = reader.read_string(sz)?;
            }
            id::CODEC_PRIVATE => {
                codec_private = Some(reader.read_bytes(sz)?);
            }
            id::CONTENT_ENCODINGS if parse_content_encodings(reader, elem_end, &mut encodings)? => {
                is_encrypted = true;
            }
            _ => {}
        }
        reader.seek_to(elem_end)?;
    }

    // Sort by ContentEncodingOrder so decoding reverses them in descending order.
    if encodings.len() > 1 {
        encodings.sort_by_key(|e| e.order);
    }

    let Some(track_num) = number else {
        return Ok(None);
    };
    let subtitle_codec = SubtitleCodec::from_codec_id(&codec_id);

    Ok(Some((
        TrackInfo {
            number: track_num,
            track_type,
            codec_id,
            subtitle_codec,
            language,
            language_bcp47,
            name,
            is_default,
            is_forced,
            codec_private,
            encodings,
        },
        is_encrypted,
        default_duration_ns,
    )))
}

/// Returns `true` if any `ContentEncoding` on this track uses `ContentEncodingType == 1` (encryption).
fn parse_content_encodings<R: Read + Seek>(
    reader: &mut EbmlReader<R>,
    end: u64,
    out: &mut Vec<ContentEncodingInfo>,
) -> Result<bool, MkvError> {
    const MAX_CONTENT_ENCODINGS: usize = 32;
    let mut is_encrypted = false;
    while let Some(hdr) = reader.read_header(end)? {
        let (_, elem_end) = checked_child_bounds(&hdr, end, EbmlParent::ContentEncodings)?;
        if hdr.id == id::CONTENT_ENCODING {
            if out.len() >= MAX_CONTENT_ENCODINGS {
                return Err(MkvError::InvalidFormat(format!(
                    "track ContentEncodings count exceeds safety limit ({MAX_CONTENT_ENCODINGS})"
                )));
            }
            let mut order = 0u64;
            let mut scope = 1u64; // Default scope = 1 (all frame contents).
            let mut enc_type = 0u64; // Default type = 0 (compression).
            let mut algo: Option<CompressionAlgo> = None;

            while let Some(sub) = reader.read_header(elem_end)? {
                let (sz, sub_end) =
                    checked_child_bounds(&sub, elem_end, EbmlParent::ContentEncoding)?;
                match sub.id {
                    id::CONTENT_ENCODING_ORDER => {
                        order = reader.read_uint(sz)?;
                    }
                    id::CONTENT_ENCODING_SCOPE => {
                        scope = reader.read_uint(sz)?;
                    }
                    id::CONTENT_ENCODING_TYPE => {
                        enc_type = reader.read_uint(sz)?;
                    }
                    id::CONTENT_COMPRESSION => {
                        algo = Some(parse_content_compression(reader, sub_end)?);
                    }
                    _ => {}
                }
                reader.seek_to(sub_end)?;
            }

            if enc_type == 1 {
                is_encrypted = true;
                out.push(ContentEncodingInfo {
                    order,
                    scope,
                    algo: CompressionAlgo::Encrypted,
                });
            } else if enc_type == 0 {
                out.push(ContentEncodingInfo {
                    order,
                    scope,
                    algo: algo.unwrap_or(CompressionAlgo::Zlib),
                });
            } else {
                // Unknown ContentEncodingType: record explicitly so extraction never silently drops it.
                out.push(ContentEncodingInfo {
                    order,
                    scope,
                    algo: CompressionAlgo::Unsupported(enc_type),
                });
            }
        }
        reader.seek_to(elem_end)?;
    }
    Ok(is_encrypted)
}

fn parse_content_compression<R: Read + Seek>(
    reader: &mut EbmlReader<R>,
    end: u64,
) -> Result<CompressionAlgo, MkvError> {
    let mut algo_id = 0u64; // Matroska default ContentCompAlgo = 0 (zlib).
    let mut settings = Vec::new();
    while let Some(hdr) = reader.read_header(end)? {
        let (sz, elem_end) = checked_child_bounds(&hdr, end, EbmlParent::ContentCompression)?;
        match hdr.id {
            id::CONTENT_COMP_ALGO => {
                algo_id = reader.read_uint(sz)?;
            }
            id::CONTENT_COMP_SETTINGS => {
                const MAX_COMP_SETTINGS_BYTES: u64 = 1024 * 1024;
                if sz > MAX_COMP_SETTINGS_BYTES {
                    return Err(MkvError::InvalidFormat(format!(
                        "ContentCompSettings size {sz} exceeds safety limit ({MAX_COMP_SETTINGS_BYTES})"
                    )));
                }
                settings = reader.read_bytes(sz)?;
            }
            _ => {}
        }
        reader.seek_to(elem_end)?;
    }
    Ok(match algo_id {
        0 => CompressionAlgo::Zlib,
        3 => CompressionAlgo::HeaderStripping(settings),
        other => CompressionAlgo::Unsupported(other),
    })
}

fn parse_cues<R: Read + Seek>(
    reader: &mut EbmlReader<R>,
    end: u64,
    unknown_size: bool,
    segment_data_start: u64,
    out: &mut HashMap<u64, Vec<u64>>,
) -> Result<(), MkvError> {
    while let Some(hdr) = reader.read_header(end)? {
        if unknown_size && is_segment_top_level_id(hdr.id) {
            reader.seek_to(hdr.header_pos)?;
            break;
        }
        let (_, elem_end) = checked_child_bounds(&hdr, end, EbmlParent::Cues)?;
        if hdr.id == id::CUE_POINT {
            while let Some(sub) = reader.read_header(elem_end)? {
                if sub.id == id::CUE_POINT || is_segment_top_level_id(sub.id) {
                    reader.seek_to(sub.header_pos)?;
                    break;
                }
                let (_, sub_end) = checked_child_bounds(&sub, elem_end, EbmlParent::CuePoint)?;
                if sub.id == id::CUE_TRACK_POSITIONS {
                    let mut track: Option<u64> = None;
                    let mut cluster_rel: Option<u64> = None;
                    while let Some(pos_el) = reader.read_header(sub_end)? {
                        let (sz, pos_end) =
                            checked_child_bounds(&pos_el, sub_end, EbmlParent::CueTrackPositions)?;
                        match pos_el.id {
                            id::CUE_TRACK => {
                                track = Some(reader.read_uint(sz)?);
                            }
                            id::CUE_CLUSTER_POSITION => {
                                cluster_rel = Some(reader.read_uint(sz)?);
                            }
                            _ => {}
                        }
                        reader.seek_to(pos_end)?;
                    }
                    if let (Some(t), Some(rel)) = (track, cluster_rel)
                        && let Some(abs) = segment_data_start.checked_add(rel)
                    {
                        out.entry(t).or_default().push(abs);
                    }
                }
                reader.seek_to(sub_end)?;
            }
        }
        reader.seek_to(elem_end)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn opus_43_rejects_oversized_and_unknown_size_metadata_children_against_parent_end() {
        // ContentCompSettings (0x4255) declaring size 16 inside ContentCompression end=6,
        // even though the backing buffer has trailing Cluster bytes.
        let mut comp_payload = vec![0x42, 0x55, 0x90]; // ID 0x4255, size 16 (0x80 | 16)
        comp_payload.extend_from_slice(&[0xAA; 32]);
        let mut r1 = EbmlReader::new(Cursor::new(&comp_payload)).expect("reader");
        let err1 = parse_content_compression(&mut r1, 6).expect_err("must reject overflow");
        assert!(matches!(err1, MkvError::MalformedEbml(_)), "{err1:?}");

        // Unknown-size child inside ContentCompression (size = 0xFF) -> MalformedEbml.
        let unknown_child = vec![0x42, 0x55, 0xFF, 0x00, 0x00, 0x00];
        let mut r2 = EbmlReader::new(Cursor::new(&unknown_child)).expect("reader");
        let err2 = parse_content_compression(&mut r2, 6).expect_err("must reject unknown size");
        assert!(matches!(err2, MkvError::MalformedEbml(_)), "{err2:?}");
    }
}
