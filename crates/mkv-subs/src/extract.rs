//! Single-pass Matroska subtitle extractor, lacing/compression decoder, ASS/SRT/WebVTT converter,
//! and Cues-accelerated preview API.

use crate::MkvError;
use crate::ebml::{EbmlReader, id, is_segment_top_level_id};
use crate::tracks::{
    CompressionAlgo, ContentEncodingInfo, MkvMetadata, SubtitleCodec, TrackInfo, TrackType,
    checked_skip_bounded, read_metadata, skip_unknown_size_element,
};
use ass_core::{AssEvent, AssTime, ScriptFile, parse_ass_bytes};
use flate2::read::ZlibDecoder;
use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek};
use std::sync::atomic::{AtomicBool, Ordering};

/// Default fallback duration (2 seconds = 200 cs) for the final subtitle block when `BlockDuration` is absent.
const FALLBACK_LAST_DURATION_CS: u32 = 200;

/// Extracted subtitle track converted to an `ass_core::ScriptFile`.
#[derive(Debug, Clone)]
pub struct ExtractedTrack {
    pub track: TrackInfo,
    pub script: ScriptFile,
    pub event_count: usize,
    /// Non-fatal problems found while converting the track (malformed blocks, invalid UTF-8,
    /// unparseable header fields...). The UI must show these; they are never silently dropped.
    pub warnings: Vec<String>,
}

#[derive(Debug)]
struct RawSubPacket {
    start_ns: u128,
    duration_ns: Option<u128>,
    payload: Vec<u8>,
}

/// Fast dense lookup table for selected Matroska track numbers.
///
/// Tracks `< 64` use a 1-cycle bitmask + direct `[u16; 64]` index table, avoiding per-block
/// `HashMap`/`HashSet` hashing on skip-heavy streams; tracks `>= 64` fall back to `HashMap`.
type ExtraCodecPrivateList = Vec<(SubtitleCodec, Vec<u8>, Vec<ContentEncodingInfo>)>;

struct TrackPacketTable {
    mask: u64,
    fast_idx: [u16; 64],
    overflow: HashMap<u64, usize>,
    tracks: Vec<TrackInfo>,
    active_encodings: Vec<Vec<ContentEncodingInfo>>,
    extra_codec_privates: Vec<ExtraCodecPrivateList>,
    default_durations_ns: Vec<Option<u64>>,
    has_frame_encodings: Vec<bool>,
    packets: Vec<Vec<RawSubPacket>>,
    truncated_blocks: Vec<usize>,
    negative_ts_blocks: Vec<usize>,
    overflow_ts_blocks: Vec<usize>,
    total_payload_bytes: Vec<usize>,
    global_truncated_blocks: usize,
}

const MAX_DECOMPRESSED_BYTES: u64 = 64 * 1024 * 1024;
const MAX_TRACK_PAYLOAD_BYTES: usize = 256 * 1024 * 1024;

impl TrackPacketTable {
    fn new(selected: Vec<TrackInfo>, default_durations: &HashMap<u64, u64>) -> Self {
        let count = selected.len();
        let mut mask = 0u64;
        let mut fast_idx = [u16::MAX; 64];
        let mut overflow = HashMap::new();
        let mut active_encodings = Vec::with_capacity(count);
        let mut extra_codec_privates = Vec::with_capacity(count);
        let mut default_durations_ns = Vec::with_capacity(count);
        let mut has_frame_encodings = Vec::with_capacity(count);
        let mut packets = Vec::with_capacity(count);

        for (slot, info) in selected.iter().enumerate() {
            let track_num = info.number;
            active_encodings.push(info.encodings.clone());
            extra_codec_privates.push(Vec::new());
            default_durations_ns.push(default_durations.get(&track_num).copied());
            has_frame_encodings.push(info.encodings.iter().any(|e| (e.scope & 1) != 0));
            packets.push(Vec::with_capacity(16));
            if track_num < 64
                && let Ok(slot_u16) = u16::try_from(slot)
            {
                let idx = usize::try_from(track_num).unwrap_or(0);
                mask |= 1u64 << idx;
                fast_idx[idx] = slot_u16;
            } else {
                overflow.insert(track_num, slot);
            }
        }

        Self {
            mask,
            fast_idx,
            overflow,
            tracks: selected,
            active_encodings,
            extra_codec_privates,
            default_durations_ns,
            has_frame_encodings,
            packets,
            truncated_blocks: vec![0; count],
            negative_ts_blocks: vec![0; count],
            overflow_ts_blocks: vec![0; count],
            total_payload_bytes: vec![0; count],
            global_truncated_blocks: 0,
        }
    }

    fn set_slot_active(&mut self, track_num: u64, slot: usize, active: bool) {
        if track_num < 64
            && let Ok(slot_u16) = u16::try_from(slot)
        {
            let idx = usize::try_from(track_num).unwrap_or(0);
            if active {
                self.mask |= 1u64 << idx;
                self.fast_idx[idx] = slot_u16;
            } else {
                self.mask &= !(1u64 << idx);
            }
        } else if active {
            self.overflow.insert(track_num, slot);
        } else {
            self.overflow.remove(&track_num);
        }
    }

    fn switch_segment(
        &mut self,
        seg_tracks: &[TrackInfo],
        seg_encrypted: &HashSet<u64>,
        seg_default_durations: &HashMap<u64, u64>,
    ) -> Result<(), MkvError> {
        if seg_tracks.is_empty() {
            return Ok(());
        }
        for slot in 0..self.tracks.len() {
            let track_num = self.tracks[slot].number;
            let Some(st) = seg_tracks.iter().find(|t| t.number == track_num) else {
                self.set_slot_active(track_num, slot, false);
                continue;
            };
            if st.track_type != TrackType::Subtitle {
                self.set_slot_active(track_num, slot, false);
                continue;
            }
            if seg_encrypted.contains(&track_num) {
                return Err(MkvError::InvalidFormat(format!(
                    "track {track_num} uses Matroska encryption which is not supported"
                )));
            }
            if st.subtitle_codec != self.tracks[slot].subtitle_codec {
                return Err(MkvError::InvalidFormat(format!(
                    "track {track_num} collides across chained segments with incompatible codecs (`{}` vs `{}`)",
                    self.tracks[slot].codec_id, st.codec_id
                )));
            }
            self.set_slot_active(track_num, slot, true);
            self.active_encodings[slot].clone_from(&st.encodings);
            self.has_frame_encodings[slot] = st.encodings.iter().any(|e| (e.scope & 1) != 0);
            self.default_durations_ns[slot] = seg_default_durations.get(&track_num).copied();
            if let Some(ref priv_bytes) = st.codec_private
                && self.tracks[slot].codec_private.as_ref() != Some(priv_bytes)
                && matches!(st.subtitle_codec, SubtitleCodec::Ass | SubtitleCodec::Ssa)
            {
                self.extra_codec_privates[slot].push((
                    st.subtitle_codec.clone(),
                    priv_bytes.clone(),
                    st.encodings.clone(),
                ));
            }
        }
        Ok(())
    }

    #[inline]
    fn record_payload_bytes(
        &mut self,
        slot: usize,
        track_num: u64,
        bytes: usize,
    ) -> Result<(), MkvError> {
        let total = self.total_payload_bytes[slot]
            .checked_add(bytes)
            .filter(|&n| n <= MAX_TRACK_PAYLOAD_BYTES)
            .ok_or_else(|| {
                MkvError::InvalidFormat(format!(
                    "track {track_num} cumulative subtitle payload exceeds safety limit ({MAX_TRACK_PAYLOAD_BYTES} bytes)"
                ))
            })?;
        self.total_payload_bytes[slot] = total;
        Ok(())
    }

    #[inline]
    fn slot_of(&self, track_num: u64) -> Option<usize> {
        if track_num < 64 {
            let idx = usize::try_from(track_num).unwrap_or(0);
            if (self.mask & (1u64 << idx)) != 0 {
                return Some(usize::from(self.fast_idx[idx]));
            }
            return None;
        }
        if self.overflow.is_empty() {
            return None;
        }
        self.overflow.get(&track_num).copied()
    }

    #[inline]
    fn all_reached(&self, limit: usize) -> bool {
        self.packets.iter().all(|v| v.len() >= limit)
    }
}

/// Extracts one or more selected subtitle tracks in a single streaming pass.
///
/// Non-selected blocks (video, audio, other subtitles) are skipped by `Seek` after reading only
/// their track-number VINT, with zero payload allocation.
///
/// # Errors
/// Returns [`MkvError`] if the Matroska stream is malformed, cancelled, or fails I/O.
pub fn extract_tracks<R: Read + Seek>(
    reader: R,
    track_numbers: &[u64],
    cancel: Option<&AtomicBool>,
    on_progress: impl FnMut(u64, u64),
) -> Result<HashMap<u64, ExtractedTrack>, MkvError> {
    extract_tracks_inner(
        reader,
        track_numbers,
        cancel,
        on_progress,
        None::<fn(&str, &SubtitleCodec, &mut String)>,
    )
}

/// Extracts one or more selected subtitle tracks in a single streaming pass, applying
/// `text_transform` in place to each non-empty `Srt` / `WebVTT` cue text (avoiding an extra
/// post-extraction pass and intermediate string allocations).
///
/// # Errors
/// Returns [`MkvError`] if the Matroska stream is malformed, cancelled, or fails I/O.
pub fn extract_tracks_with_text_transform<R: Read + Seek>(
    reader: R,
    track_numbers: &[u64],
    cancel: Option<&AtomicBool>,
    on_progress: impl FnMut(u64, u64),
    text_transform: impl FnMut(&str, &SubtitleCodec, &mut String),
) -> Result<HashMap<u64, ExtractedTrack>, MkvError> {
    extract_tracks_inner(
        reader,
        track_numbers,
        cancel,
        on_progress,
        Some(text_transform),
    )
}

fn extract_tracks_inner<R: Read + Seek, F: FnMut(&str, &SubtitleCodec, &mut String)>(
    reader: R,
    track_numbers: &[u64],
    cancel: Option<&AtomicBool>,
    mut on_progress: impl FnMut(u64, u64),
    text_transform: Option<F>,
) -> Result<HashMap<u64, ExtractedTrack>, MkvError> {
    let mut ebml = EbmlReader::new(reader)?;
    let mut meta = read_metadata(&mut ebml, false, false, cancel)?;
    let selected = validate_selected_tracks(&mut meta, track_numbers)?;
    if selected.is_empty() {
        return Ok(HashMap::new());
    }
    let mut table = TrackPacketTable::new(selected, &meta.default_durations_ns);
    let total_len = ebml.len();

    if !meta.extra_segments.is_empty() {
        table.switch_segment(
            meta.primary_tracks(),
            &meta.encrypted_tracks,
            &meta.default_durations_ns,
        )?;
    }

    let scan_start = meta.first_cluster_pos.unwrap_or(meta.segment_data_start);
    scan_segment_clusters(
        &mut ebml,
        scan_start,
        meta.segment_end,
        meta.timestamp_scale_ns,
        total_len,
        &mut table,
        None,
        None,
        cancel,
        &mut on_progress,
    )?;

    for seg in &meta.extra_segments {
        table.switch_segment(
            &seg.tracks,
            &seg.encrypted_tracks,
            &seg.default_durations_ns,
        )?;
        let seg_start = seg.first_cluster_pos.unwrap_or(seg.data_start);
        scan_segment_clusters(
            &mut ebml,
            seg_start,
            seg.end,
            seg.timestamp_scale_ns,
            total_len,
            &mut table,
            None,
            None,
            cancel,
            &mut on_progress,
        )?;
    }

    on_progress(total_len, total_len);
    build_extracted_scripts(table, text_transform)
}

#[allow(clippy::too_many_arguments)]
fn scan_segment_clusters<R: Read + Seek>(
    ebml: &mut EbmlReader<R>,
    scan_start: u64,
    segment_end: u64,
    timestamp_scale_ns: u64,
    total_len: u64,
    table: &mut TrackPacketTable,
    early_stop_limit: Option<usize>,
    skip_clusters: Option<&HashSet<u64>>,
    cancel: Option<&AtomicBool>,
    on_progress: &mut impl FnMut(u64, u64),
) -> Result<(), MkvError> {
    ebml.seek_to(scan_start)?;
    while let Some(hdr) = ebml.read_header(segment_end)? {
        if is_cancelled(cancel) {
            return Err(MkvError::Cancelled);
        }
        if let Some(limit) = early_stop_limit
            && table.all_reached(limit)
        {
            break;
        }
        on_progress(ebml.pos(), total_len);

        if hdr.id == id::CLUSTER {
            if skip_clusters.is_some_and(|s| s.contains(&hdr.header_pos)) {
                checked_skip_bounded(ebml, &hdr, segment_end)?;
                continue;
            }
            scan_cluster(
                ebml,
                hdr.end_pos().map(|e| e.min(segment_end)),
                segment_end,
                timestamp_scale_ns,
                table,
                early_stop_limit,
                cancel,
            )?;
        } else {
            checked_skip_bounded(ebml, &hdr, segment_end)?;
        }
    }
    Ok(())
}

/// Extracts at most the first `max_events` events of a single subtitle track.
///
/// Uses `Cues` to jump directly to cued clusters when the track is indexed in `Cues`, and falls
/// back to sequential cluster scanning if `Cues` are absent or yield fewer than `max_events`.
///
/// # Errors
/// Returns [`MkvError`] if the Matroska stream is malformed, cancelled, or fails I/O.
#[allow(clippy::too_many_lines)]
pub fn preview_track<R: Read + Seek>(
    reader: R,
    track_number: u64,
    max_events: usize,
    cancel: Option<&AtomicBool>,
) -> Result<ExtractedTrack, MkvError> {
    let mut ebml = EbmlReader::new(reader)?;
    let mut meta = read_metadata(&mut ebml, true, true, cancel)?;
    let selected = validate_selected_tracks(&mut meta, &[track_number])?;
    let mut table = TrackPacketTable::new(selected, &meta.default_durations_ns);
    let limit = max_events.max(1);
    let total_len = ebml.len();

    if !meta.extra_segments.is_empty() {
        table.switch_segment(
            meta.primary_tracks(),
            &meta.encrypted_tracks,
            &meta.default_durations_ns,
        )?;
    }

    let mut visited_clusters = HashSet::new();
    let mut used_cues = false;
    let mut used_fallback = false;
    let mut cue_warnings = Vec::new();
    let max_segment_end = meta
        .extra_segments
        .iter()
        .fold(meta.segment_end, |acc, s| acc.max(s.end));
    let mut active_extra_seg: Option<usize> = None;

    if let Some(cued_clusters) = meta.cue_clusters_by_track.get(&track_number) {
        let first_cued_in_primary = cued_clusters
            .iter()
            .copied()
            .find(|&pos| pos < meta.segment_end);

        // If Cluster 0 precedes the first cued cluster, inspect it first so uncued earliest events
        // in Cluster 0 are not skipped when Cues point only to later clusters.
        if let (Some(first_pos), Some(first_cued)) = (meta.first_cluster_pos, first_cued_in_primary)
            && first_pos < first_cued
            && first_pos < meta.segment_end
        {
            ebml.seek_to(first_pos)?;
            if let Some(hdr) = ebml.read_header(meta.segment_end)?
                && hdr.id == id::CLUSTER
            {
                visited_clusters.insert(hdr.header_pos);
                scan_cluster(
                    &mut ebml,
                    hdr.end_pos().map(|e| e.min(meta.segment_end)),
                    meta.segment_end,
                    meta.timestamp_scale_ns,
                    &mut table,
                    Some(limit),
                    cancel,
                )?;
            }
        }

        for &cluster_pos in cued_clusters {
            if is_cancelled(cancel) {
                return Err(MkvError::Cancelled);
            }
            if table.all_reached(limit) {
                break;
            }
            if visited_clusters.contains(&cluster_pos) {
                continue;
            }
            let (target_seg, target_seg_end, target_ts_scale) = if cluster_pos < meta.segment_end {
                (None, meta.segment_end, meta.timestamp_scale_ns)
            } else if let Some((seg_idx, seg)) = meta
                .extra_segments
                .iter()
                .enumerate()
                .find(|(_, s)| cluster_pos >= s.data_start && cluster_pos < s.end)
            {
                (Some(seg_idx), seg.end, seg.timestamp_scale_ns)
            } else {
                cue_warnings.push(format!(
                    "Cues offset {cluster_pos} exceeds segment end {max_segment_end}; falling back to sequential cluster scan"
                ));
                break;
            };
            if target_seg != active_extra_seg {
                if let Some(seg_idx) = target_seg {
                    let seg = &meta.extra_segments[seg_idx];
                    table.switch_segment(
                        &seg.tracks,
                        &seg.encrypted_tracks,
                        &seg.default_durations_ns,
                    )?;
                } else {
                    table.switch_segment(
                        meta.primary_tracks(),
                        &meta.encrypted_tracks,
                        &meta.default_durations_ns,
                    )?;
                }
                active_extra_seg = target_seg;
            }
            ebml.seek_to(cluster_pos)?;
            match ebml.read_header(target_seg_end) {
                Ok(Some(hdr)) if hdr.id == id::CLUSTER => {
                    let pkt_len_before = table.packets.first().map_or(0, Vec::len);
                    let bytes_before = table.total_payload_bytes.first().copied().unwrap_or(0);
                    let trunc_before = table.truncated_blocks.first().copied().unwrap_or(0);
                    let neg_before = table.negative_ts_blocks.first().copied().unwrap_or(0);
                    let ovf_before = table.overflow_ts_blocks.first().copied().unwrap_or(0);
                    let global_trunc_before = table.global_truncated_blocks;

                    match scan_cluster(
                        &mut ebml,
                        hdr.end_pos().map(|e| e.min(target_seg_end)),
                        target_seg_end,
                        target_ts_scale,
                        &mut table,
                        Some(limit),
                        cancel,
                    ) {
                        Ok(()) => {
                            used_cues = true;
                            visited_clusters.insert(hdr.header_pos);
                        }
                        Err(MkvError::MalformedEbml(msg)) => {
                            if let Some(pkts) = table.packets.first_mut() {
                                pkts.truncate(pkt_len_before);
                            }
                            if let Some(b) = table.total_payload_bytes.first_mut() {
                                *b = bytes_before;
                            }
                            if let Some(t) = table.truncated_blocks.first_mut() {
                                *t = trunc_before;
                            }
                            if let Some(n) = table.negative_ts_blocks.first_mut() {
                                *n = neg_before;
                            }
                            if let Some(o) = table.overflow_ts_blocks.first_mut() {
                                *o = ovf_before;
                            }
                            table.global_truncated_blocks = global_trunc_before;
                            cue_warnings.push(format!(
                                "Cues cluster scan failed at offset {cluster_pos} ({msg}); falling back to sequential cluster scan"
                            ));
                            break;
                        }
                        Err(err) => return Err(err),
                    }
                }
                Ok(Some(hdr)) => {
                    cue_warnings.push(format!(
                        "Cues offset {cluster_pos} pointed to element 0x{:X} instead of Cluster; falling back to sequential cluster scan",
                        hdr.id
                    ));
                    break;
                }
                Ok(None) => {
                    cue_warnings.push(format!(
                        "Cues offset {cluster_pos} reached end of segment; falling back to sequential cluster scan"
                    ));
                    break;
                }
                Err(MkvError::MalformedEbml(msg)) => {
                    cue_warnings.push(format!(
                        "Cues offset {cluster_pos} had malformed EBML ({msg}); falling back to sequential cluster scan"
                    ));
                    break;
                }
                Err(err) => return Err(err),
            }
        }
    }

    if !table.all_reached(limit) {
        if active_extra_seg.is_some() {
            table.switch_segment(
                meta.primary_tracks(),
                &meta.encrypted_tracks,
                &meta.default_durations_ns,
            )?;
        }
        if used_cues {
            used_fallback = true;
        }
        let scan_start = meta.first_cluster_pos.unwrap_or(meta.segment_data_start);
        let skip_ref = (!visited_clusters.is_empty()).then_some(&visited_clusters);
        scan_segment_clusters(
            &mut ebml,
            scan_start,
            meta.segment_end,
            meta.timestamp_scale_ns,
            total_len,
            &mut table,
            Some(limit),
            skip_ref,
            cancel,
            &mut |_, _| {},
        )?;
    }

    for seg in &meta.extra_segments {
        if table.all_reached(limit) {
            break;
        }
        table.switch_segment(
            &seg.tracks,
            &seg.encrypted_tracks,
            &seg.default_durations_ns,
        )?;
        let seg_start = seg.first_cluster_pos.unwrap_or(seg.data_start);
        let skip_ref = (!visited_clusters.is_empty()).then_some(&visited_clusters);
        scan_segment_clusters(
            &mut ebml,
            seg_start,
            seg.end,
            seg.timestamp_scale_ns,
            total_len,
            &mut table,
            Some(limit),
            skip_ref,
            cancel,
            &mut |_, _| {},
        )?;
    }

    if let Some(list) = table.packets.first_mut() {
        if used_cues || used_fallback {
            list.sort_by_key(|p| p.start_ns);
        }
        list.truncate(limit);
    }

    let mut map = build_extracted_scripts(table, None::<fn(&str, &SubtitleCodec, &mut String)>)?;
    let mut extracted = map
        .remove(&track_number)
        .ok_or(MkvError::TrackNotFound(track_number))?;
    if !cue_warnings.is_empty() {
        extracted.warnings.extend(cue_warnings);
    }
    Ok(extracted)
}

fn validate_selected_tracks(
    meta: &mut MkvMetadata,
    track_numbers: &[u64],
) -> Result<Vec<TrackInfo>, MkvError> {
    if track_numbers.is_empty() {
        return Ok(Vec::new());
    }
    let mut tracks_opt: Vec<Option<TrackInfo>> = meta.tracks.drain(..).map(Some).collect();
    let mut idx_by_num: HashMap<u64, usize> = HashMap::with_capacity(tracks_opt.len());
    for (idx, t_opt) in tracks_opt.iter().enumerate() {
        if let Some(t) = t_opt {
            idx_by_num.insert(t.number, idx);
        }
    }

    let mut selected = Vec::with_capacity(track_numbers.len());
    for &num in track_numbers {
        let &idx = idx_by_num.get(&num).ok_or(MkvError::TrackNotFound(num))?;
        let Some(info) = tracks_opt[idx].take() else {
            // Duplicate track number in `track_numbers`: already moved into `selected`.
            continue;
        };
        if meta.encrypted_tracks.contains(&num) && meta.primary_track_matches(num, info.track_type)
        {
            return Err(MkvError::InvalidFormat(format!(
                "track {num} uses Matroska encryption which is not supported"
            )));
        }
        if !info.subtitle_codec.is_supported_text() {
            return Err(MkvError::UnsupportedCodec {
                track: num,
                codec: info.codec_id,
            });
        }
        selected.push(info);
    }
    Ok(selected)
}

#[allow(clippy::too_many_arguments)]
fn scan_cluster<R: Read + Seek>(
    reader: &mut EbmlReader<R>,
    cluster_end_opt: Option<u64>,
    segment_end: u64,
    timestamp_scale_ns: u64,
    table: &mut TrackPacketTable,
    early_stop_limit: Option<usize>,
    cancel: Option<&AtomicBool>,
) -> Result<(), MkvError> {
    let limit = cluster_end_opt.unwrap_or(segment_end);
    let mut cluster_ts: u64 = 0;

    while let Some(hdr) = reader.read_header(limit)? {
        if is_cancelled(cancel) {
            return Err(MkvError::Cancelled);
        }

        // Unknown-size cluster ends as soon as we encounter another top-level Segment element.
        if cluster_end_opt.is_none() && is_segment_top_level_id(hdr.id) {
            reader.seek_to(hdr.header_pos)?;
            break;
        }

        match hdr.id {
            id::CLUSTER_TIMESTAMP => {
                let Some(sz) = hdr.size else {
                    return Err(MkvError::MalformedEbml(format!(
                        "Cluster Timestamp at offset {} cannot have unknown size",
                        hdr.header_pos
                    )));
                };
                if sz > 8 || hdr.data_pos.checked_add(sz).is_none_or(|e| e > limit) {
                    return Err(MkvError::MalformedEbml(format!(
                        "Cluster Timestamp at offset {} (size {sz}) exceeds cluster limit {limit}",
                        hdr.header_pos
                    )));
                }
                cluster_ts = reader.read_uint(sz)?;
            }
            id::SIMPLE_BLOCK => {
                let Some(sz) = hdr.size else {
                    skip_unknown_size_element(reader, limit)?;
                    continue;
                };
                if hdr.data_pos.checked_add(sz).is_none_or(|e| e > limit) {
                    return Err(MkvError::MalformedEbml(format!(
                        "SimpleBlock at offset {} (size {sz}) exceeds cluster limit {limit}",
                        hdr.header_pos
                    )));
                }
                read_or_skip_block(reader, sz, cluster_ts, None, timestamp_scale_ns, table)?;
            }
            id::BLOCK_GROUP => {
                let bg_end = hdr.end_pos().map_or(limit, |e| e.min(limit));
                parse_block_group(
                    reader,
                    bg_end,
                    hdr.size.is_none(),
                    cluster_ts,
                    timestamp_scale_ns,
                    table,
                )?;
                if hdr.size.is_some() {
                    reader.seek_to(bg_end)?;
                }
            }
            _ => {
                checked_skip_bounded(reader, &hdr, limit)?;
            }
        }

        if let Some(max_ev) = early_stop_limit
            && table.all_reached(max_ev)
        {
            break;
        }
    }

    Ok(())
}

struct PendingBlock {
    slot: usize,
    track_num: u64,
    rel_ts: i16,
    lacing: u8,
    raw_payload: Vec<u8>,
}

fn parse_block_group<R: Read + Seek>(
    reader: &mut EbmlReader<R>,
    bg_end: u64,
    unknown_size: bool,
    cluster_ts: u64,
    timestamp_scale_ns: u64,
    table: &mut TrackPacketTable,
) -> Result<(), MkvError> {
    let mut pending: Option<PendingBlock> = None;
    let mut block_duration_ticks: Option<u64> = None;

    while let Some(hdr) = reader.read_header(bg_end)? {
        if unknown_size
            && (is_segment_top_level_id(hdr.id)
                || matches!(
                    hdr.id,
                    id::CLUSTER_TIMESTAMP | id::SIMPLE_BLOCK | id::BLOCK_GROUP
                ))
        {
            reader.seek_to(hdr.header_pos)?;
            break;
        }
        let Some(sz) = hdr.size else {
            return Err(MkvError::MalformedEbml(format!(
                "unknown-size child element 0x{:X} inside BlockGroup at offset {}",
                hdr.id, hdr.header_pos
            )));
        };
        if hdr.data_pos.checked_add(sz).is_none_or(|e| e > bg_end) {
            return Err(MkvError::MalformedEbml(format!(
                "BlockGroup child 0x{:X} at offset {} (size {sz}) exceeds BlockGroup end {bg_end}",
                hdr.id, hdr.header_pos
            )));
        }
        let elem_end = hdr.data_pos + sz;
        match hdr.id {
            id::BLOCK => {
                pending = read_block_in_place(reader, sz, table)?;
            }
            id::BLOCK_DURATION => {
                block_duration_ticks = Some(reader.read_uint(sz)?);
            }
            _ => {}
        }
        reader.seek_to(elem_end)?;
    }

    if let Some(blk) = pending {
        let block_duration_ns = block_duration_ticks
            .map(|ticks| u128::from(ticks).saturating_mul(u128::from(timestamp_scale_ns)));
        push_block_payload(
            blk.slot,
            blk.track_num,
            cluster_ts,
            blk.rel_ts,
            blk.lacing,
            blk.raw_payload,
            block_duration_ns,
            timestamp_scale_ns,
            table,
        )?;
    }

    Ok(())
}

/// Single-pass `Block` reader: peeks track number, skips unselected tracks with zero allocation,
/// and reads selected track header + payload in place without seeking backward.
#[inline]
fn read_block_in_place<R: Read + Seek>(
    reader: &mut EbmlReader<R>,
    block_size: u64,
    table: &mut TrackPacketTable,
) -> Result<Option<PendingBlock>, MkvError> {
    if block_size < 4 {
        table.global_truncated_blocks += 1;
        reader.skip(block_size)?;
        return Ok(None);
    }
    let (track_num, vint_len) = reader.read_vint_uint()?;
    let Some(remaining) = block_size.checked_sub(vint_len) else {
        return Err(MkvError::MalformedEbml(
            "block shorter than track VINT".to_owned(),
        ));
    };

    let Some(slot) = table.slot_of(track_num) else {
        reader.skip(remaining)?;
        return Ok(None);
    };

    if remaining < 3 {
        table.truncated_blocks[slot] += 1;
        reader.skip(remaining)?;
        return Ok(None);
    }

    let mut hdr_bytes = [0u8; 3];
    reader.read_exact(&mut hdr_bytes)?;
    let rel_ts = i16::from_be_bytes([hdr_bytes[0], hdr_bytes[1]]);
    let flags = hdr_bytes[2];
    let lacing = (flags >> 1) & 0x03;
    let payload_len = remaining - 3;
    let raw_payload = reader.read_bytes(payload_len)?;

    Ok(Some(PendingBlock {
        slot,
        track_num,
        rel_ts,
        lacing,
        raw_payload,
    }))
}

#[inline]
fn read_or_skip_block<R: Read + Seek>(
    reader: &mut EbmlReader<R>,
    block_size: u64,
    cluster_ts: u64,
    duration_ns: Option<u128>,
    timestamp_scale_ns: u64,
    table: &mut TrackPacketTable,
) -> Result<(), MkvError> {
    if let Some(blk) = read_block_in_place(reader, block_size, table)? {
        push_block_payload(
            blk.slot,
            blk.track_num,
            cluster_ts,
            blk.rel_ts,
            blk.lacing,
            blk.raw_payload,
            duration_ns,
            timestamp_scale_ns,
            table,
        )?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn push_block_payload(
    slot: usize,
    track_num: u64,
    cluster_ts: u64,
    rel_ts: i16,
    lacing: u8,
    raw_payload: Vec<u8>,
    duration_ns: Option<u128>,
    timestamp_scale_ns: u64,
    table: &mut TrackPacketTable,
) -> Result<(), MkvError> {
    let abs_ticks = if rel_ts >= 0 {
        let rel = u64::from(rel_ts.cast_unsigned());
        if let Some(v) = cluster_ts.checked_add(rel) {
            v
        } else {
            table.overflow_ts_blocks[slot] += 1;
            u64::MAX
        }
    } else {
        let abs_rel = u64::from(rel_ts.unsigned_abs());
        if abs_rel > cluster_ts {
            table.negative_ts_blocks[slot] += 1;
        }
        cluster_ts.saturating_sub(abs_rel)
    };
    let start_ns =
        if let Some(v) = u128::from(abs_ticks).checked_mul(u128::from(timestamp_scale_ns)) {
            v
        } else {
            table.overflow_ts_blocks[slot] += 1;
            u128::MAX
        };
    let default_dur_ns = table.default_durations_ns[slot].map(u128::from);
    let has_frame_enc = table.has_frame_encodings[slot];
    // Common unlaced, unencoded subtitle block: move `raw_payload` directly with zero extra allocs.
    if lacing == 0 && !has_frame_enc {
        let len = raw_payload.len();
        table.record_payload_bytes(slot, track_num, len)?;
        table.packets[slot].push(RawSubPacket {
            start_ns,
            duration_ns: duration_ns.or(default_dur_ns),
            payload: raw_payload,
        });
        return Ok(());
    }

    let frames = unlace_frames(&raw_payload, lacing)?;
    let frame_count = frames.len() as u128;
    let per_frame_dur = duration_ns
        .map(|d| d / frame_count.max(1))
        .or(default_dur_ns);
    let frame_step = per_frame_dur;

    let mut block_decoded_bytes = 0u64;
    for (idx, frame) in frames.into_iter().enumerate() {
        let decoded = apply_content_encodings(track_num, frame, &table.active_encodings[slot])?;
        block_decoded_bytes = block_decoded_bytes
            .checked_add(decoded.len() as u64)
            .filter(|&n| n <= MAX_DECOMPRESSED_BYTES)
            .ok_or_else(|| {
                MkvError::InvalidFormat(format!(
                    "track {track_num} laced block decoded payload exceeds safety limit ({MAX_DECOMPRESSED_BYTES} bytes)"
                ))
            })?;
        table.record_payload_bytes(slot, track_num, decoded.len())?;
        let frame_start = match frame_step {
            Some(step) if idx > 0 => start_ns.saturating_add(step.saturating_mul(idx as u128)),
            _ => start_ns,
        };
        table.packets[slot].push(RawSubPacket {
            start_ns: frame_start,
            duration_ns: per_frame_dur,
            payload: decoded,
        });
    }

    Ok(())
}

fn unlace_frames(data: &[u8], lacing: u8) -> Result<Vec<&[u8]>, MkvError> {
    if lacing == 0 {
        return Ok(vec![data]);
    }
    if data.is_empty() {
        return Err(MkvError::MalformedEbml(
            "laced block has empty payload".to_owned(),
        ));
    }
    let frame_count = usize::from(data[0]) + 1;
    let mut pos = 1usize;

    match lacing {
        // 1: Xiph lacing
        1 => {
            let mut sizes = Vec::with_capacity(frame_count);
            for _ in 0..(frame_count - 1) {
                let mut sz = 0usize;
                loop {
                    let &b = data.get(pos).ok_or_else(|| {
                        MkvError::MalformedEbml("truncated Xiph lace size".to_owned())
                    })?;
                    pos += 1;
                    sz = sz.checked_add(usize::from(b)).ok_or_else(|| {
                        MkvError::MalformedEbml("Xiph lace size overflow".to_owned())
                    })?;
                    if b != 255 {
                        break;
                    }
                }
                sizes.push(sz);
            }
            slice_laced_frames(data, pos, &sizes)
        }
        // 2: Fixed-size lacing
        2 => {
            let rem = data.len() - pos;
            if !rem.is_multiple_of(frame_count) {
                return Err(MkvError::MalformedEbml(
                    "fixed-size laced block payload not divisible by frame count".to_owned(),
                ));
            }
            let each = rem / frame_count;
            let mut out = Vec::with_capacity(frame_count);
            for i in 0..frame_count {
                let s = pos + i * each;
                out.push(&data[s..s + each]);
            }
            Ok(out)
        }
        // 3: EBML lacing (lacing is 2-bit `(flags >> 1) & 0x03`, and 0 returned above)
        _ => {
            if frame_count == 1 {
                return Ok(vec![&data[pos..]]);
            }
            let mut sizes = Vec::with_capacity(frame_count);
            let (first_sz, used) = read_slice_vint_uint(&data[pos..])?;
            pos += used;
            let mut prev = i64::try_from(first_sz)
                .map_err(|_| MkvError::MalformedEbml("EBML lace size overflow".to_owned()))?;
            let first_usize = usize::try_from(first_sz)
                .map_err(|_| MkvError::MalformedEbml("EBML lace size overflow".to_owned()))?;
            sizes.push(first_usize);

            for _ in 1..(frame_count - 1) {
                let (delta, used_d) = read_slice_vint_sint(&data[pos..])?;
                pos += used_d;
                prev = prev.checked_add(delta).ok_or_else(|| {
                    MkvError::MalformedEbml("EBML lace signed delta overflow".to_owned())
                })?;
                let sz = usize::try_from(prev).map_err(|_| {
                    MkvError::MalformedEbml("negative EBML lace frame size".to_owned())
                })?;
                sizes.push(sz);
            }
            slice_laced_frames(data, pos, &sizes)
        }
    }
}

fn slice_laced_frames<'a>(
    data: &'a [u8],
    mut pos: usize,
    leading_sizes: &[usize],
) -> Result<Vec<&'a [u8]>, MkvError> {
    let mut out = Vec::with_capacity(leading_sizes.len() + 1);
    for &sz in leading_sizes {
        let end = pos
            .checked_add(sz)
            .ok_or_else(|| MkvError::MalformedEbml("lace size overflow".to_owned()))?;
        if end > data.len() {
            return Err(MkvError::MalformedEbml(
                "laced frame exceeds block boundary".to_owned(),
            ));
        }
        out.push(&data[pos..end]);
        pos = end;
    }
    out.push(&data[pos..]);
    Ok(out)
}

fn read_slice_vint_uint(buf: &[u8]) -> Result<(u64, usize), MkvError> {
    let &first = buf
        .first()
        .ok_or_else(|| MkvError::MalformedEbml("truncated EBML lace VINT".to_owned()))?;
    let lz = first.leading_zeros() as usize;
    if lz > 7 || 1 + lz > buf.len() {
        return Err(MkvError::MalformedEbml("invalid EBML lace VINT".to_owned()));
    }
    let mask = if lz == 7 { 0u8 } else { (1u8 << (7 - lz)) - 1 };
    let mut val = u64::from(first & mask);
    for &b in &buf[1..=lz] {
        val = (val << 8) | u64::from(b);
    }
    Ok((val, 1 + lz))
}

fn read_slice_vint_sint(buf: &[u8]) -> Result<(i64, usize), MkvError> {
    let (raw, len) = read_slice_vint_uint(buf)?;
    let bias = (1i64 << (7 * len - 1)) - 1;
    let signed = i64::try_from(raw)
        .map_err(|_| MkvError::MalformedEbml("EBML lace sint overflow".to_owned()))?
        - bias;
    Ok((signed, len))
}

fn apply_content_encodings(
    track: u64,
    frame: &[u8],
    encodings: &[ContentEncodingInfo],
) -> Result<Vec<u8>, MkvError> {
    apply_content_encodings_with_scope(track, frame, encodings, 1)
}

fn apply_content_encodings_with_scope(
    track: u64,
    frame: &[u8],
    encodings: &[ContentEncodingInfo],
    scope_bit: u64,
) -> Result<Vec<u8>, MkvError> {
    if encodings.is_empty() {
        if (frame.len() as u64) > MAX_DECOMPRESSED_BYTES {
            return Err(MkvError::InvalidFormat(format!(
                "track {track} frame payload exceeds safety limit"
            )));
        }
        return Ok(frame.to_vec());
    }
    let mut cur = frame.to_vec();
    // Reverse ContentEncodingOrder when decoding.
    for enc in encodings.iter().rev() {
        if enc.scope & scope_bit == 0 {
            continue;
        }
        match &enc.algo {
            CompressionAlgo::Zlib => {
                let mut decoder = ZlibDecoder::new(cur.as_slice());
                let mut decompressed = Vec::new();
                decoder
                    .by_ref()
                    .take(MAX_DECOMPRESSED_BYTES + 1)
                    .read_to_end(&mut decompressed)
                    .map_err(|source| MkvError::Decompress { track, source })?;
                if (decompressed.len() as u64) > MAX_DECOMPRESSED_BYTES {
                    return Err(MkvError::InvalidFormat(format!(
                        "track {track} zlib payload exceeds safety limit"
                    )));
                }
                cur = decompressed;
            }
            CompressionAlgo::HeaderStripping(prefix) => {
                let total = prefix
                    .len()
                    .checked_add(cur.len())
                    .filter(|&n| (n as u64) <= MAX_DECOMPRESSED_BYTES)
                    .ok_or_else(|| {
                        MkvError::InvalidFormat(format!(
                            "track {track} header-stripped payload exceeds safety limit"
                        ))
                    })?;
                let mut restored = Vec::with_capacity(total);
                restored.extend_from_slice(prefix);
                restored.extend_from_slice(&cur);
                cur = restored;
            }
            CompressionAlgo::Unsupported(algo) => {
                return Err(MkvError::InvalidFormat(format!(
                    "track {track} uses unsupported ContentCompAlgo {algo}"
                )));
            }
        }
    }
    Ok(cur)
}

#[inline]
fn ns_to_ass_time(ns: u128) -> AssTime {
    let cs = ns.saturating_add(5_000_000) / 10_000_000;
    AssTime::from_cs(u32::try_from(cs).unwrap_or(u32::MAX))
}

#[inline]
fn is_cancelled(cancel: Option<&AtomicBool>) -> bool {
    cancel.is_some_and(|c| c.load(Ordering::Relaxed))
}

/// Fills missing `duration_ns` entries using the next strictly greater packet `start_ns`
/// in chronological order (handling out-of-order ASS blocks and equal-timestamp packets),
/// falling back to `FALLBACK_LAST_DURATION_CS` when no later packet exists.
fn fill_missing_durations(raw_list: &mut [RawSubPacket]) {
    if !raw_list.iter().any(|p| p.duration_ns.is_none()) {
        return;
    }
    let mut sorted_starts: Vec<u128> = raw_list.iter().map(|p| p.start_ns).collect();
    sorted_starts.sort_unstable();
    let fallback_ns = u128::from(FALLBACK_LAST_DURATION_CS) * 10_000_000;

    for pkt in raw_list.iter_mut() {
        if pkt.duration_ns.is_none() {
            let next_pos = sorted_starts.partition_point(|&t| t <= pkt.start_ns);
            if let Some(&next_start) = sorted_starts.get(next_pos) {
                pkt.duration_ns = Some(next_start - pkt.start_ns);
            } else {
                pkt.duration_ns = Some(fallback_ns);
            }
        }
    }
}

fn build_extracted_scripts<F: FnMut(&str, &SubtitleCodec, &mut String)>(
    mut table: TrackPacketTable,
    mut text_transform: Option<F>,
) -> Result<HashMap<u64, ExtractedTrack>, MkvError> {
    let mut out = HashMap::with_capacity(table.tracks.len());
    let global_trunc = table.global_truncated_blocks;

    let tracks = std::mem::take(&mut table.tracks);
    let extra_privs_vec = std::mem::take(&mut table.extra_codec_privates);
    let packets_vec = std::mem::take(&mut table.packets);
    let trunc_vec = std::mem::take(&mut table.truncated_blocks);
    let neg_vec = std::mem::take(&mut table.negative_ts_blocks);
    let ovf_vec = std::mem::take(&mut table.overflow_ts_blocks);

    for (((((info, extra_privs), mut raw_list), trunc), neg), ovf) in tracks
        .into_iter()
        .zip(extra_privs_vec)
        .zip(packets_vec)
        .zip(trunc_vec)
        .zip(neg_vec)
        .zip(ovf_vec)
    {
        let track_num = info.number;
        if raw_list.is_empty() {
            return Err(MkvError::EmptyTrack {
                track: track_num,
                reason: "no subtitle blocks were found for this track in any Cluster".to_owned(),
            });
        }

        fill_missing_durations(&mut raw_list);

        let mut warnings = Vec::new();
        if global_trunc > 0 || trunc > 0 {
            warnings.push(format!(
                "{} truncated block(s) (< 4 bytes / missing header) were skipped",
                global_trunc + trunc
            ));
        }
        if neg > 0 {
            warnings.push(format!(
                "{neg} block(s) had negative effective timestamps and were clamped to 0:00:00.00"
            ));
        }
        if ovf > 0 {
            warnings.push(format!(
                "{ovf} block(s) had overflowing timestamps and were clamped"
            ));
        }

        let script = match &info.subtitle_codec {
            SubtitleCodec::Ass | SubtitleCodec::Ssa => {
                build_ass_script(&info, &extra_privs, &raw_list, &mut warnings)
            }
            SubtitleCodec::Srt | SubtitleCodec::WebVtt => build_text_script(
                raw_list,
                &info.subtitle_codec,
                text_transform.as_mut(),
                &mut warnings,
            ),
            SubtitleCodec::UnsupportedImage(c) | SubtitleCodec::Other(c) => {
                return Err(MkvError::UnsupportedCodec {
                    track: track_num,
                    codec: c.clone(),
                });
            }
        };

        let event_count = script
            .events_section()
            .map_or(0, ass_core::EventsSection::event_count);
        if event_count == 0 {
            return Err(MkvError::EmptyTrack {
                track: track_num,
                reason: "blocks were present but contained no valid subtitle events".to_owned(),
            });
        }

        out.insert(
            track_num,
            ExtractedTrack {
                track: info,
                script,
                event_count,
                warnings,
            },
        );
    }

    Ok(out)
}

/// Single-pass replacement of `\r\n` / `\r` / `\n` with `\N` and stripping of `\0`.
fn clean_text_newlines_and_nuls(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(bytes.len() + 8);
    let mut i = 0;
    let mut run_start = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\r' => {
                if i > run_start {
                    out.push_str(&s[run_start..i]);
                }
                out.push_str(r"\N");
                if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                    i += 2;
                } else {
                    i += 1;
                }
                run_start = i;
            }
            b'\n' => {
                if i > run_start {
                    out.push_str(&s[run_start..i]);
                }
                out.push_str(r"\N");
                i += 1;
                run_start = i;
            }
            0 => {
                if i > run_start {
                    out.push_str(&s[run_start..i]);
                }
                i += 1;
                run_start = i;
            }
            _ => i += 1,
        }
    }
    if run_start < bytes.len() {
        out.push_str(&s[run_start..]);
    }
    out
}

const fn ssa_to_ass_alignment(ssa: i32) -> i32 {
    match ssa {
        1 => 1,
        3 => 3,
        5 => 7,
        6 => 8,
        7 => 9,
        9 => 4,
        10 => 5,
        11 => 6,
        _ => 2,
    }
}

fn ssa_color_to_ass(raw: &str, alpha_level: Option<u8>) -> String {
    let trimmed = raw.trim();
    let parsed_val: Option<u32> = if let Some(hex) = trimmed
        .strip_prefix("&H")
        .or_else(|| trimmed.strip_prefix("&h"))
    {
        let hex_clean = hex.trim_end_matches('&');
        u32::from_str_radix(hex_clean, 16).ok()
    } else if let Ok(v) = trimmed.parse::<i64>() {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        Some(v as u32)
    } else {
        None
    };

    if let Some(val) = parsed_val {
        let bgr = val & 0x00FF_FFFF;
        let raw_alpha = (val >> 24) & 0xFF;
        let alpha = if raw_alpha != 0 {
            raw_alpha
        } else if let Some(a) = alpha_level
            && a != 0
        {
            u32::from(a)
        } else {
            0
        };
        format!("&H{alpha:02X}{bgr:06X}")
    } else {
        trimmed.to_owned()
    }
}

fn parse_codec_private_script(
    codec: &SubtitleCodec,
    decoded_priv: &[u8],
    warnings: &mut Vec<String>,
) -> ScriptFile {
    if *codec == SubtitleCodec::Ssa {
        return parse_ssa_codec_private(decoded_priv, warnings);
    }
    let (outcome, _) = parse_ass_bytes(decoded_priv);
    let real_warnings: Vec<_> = outcome
        .warnings
        .iter()
        .filter(|w| w.message != "missing [Events] section")
        .collect();
    if !real_warnings.is_empty() {
        warnings.push(format!(
            "the track header (CodecPrivate) had {} problem(s); first: line {}: {}",
            real_warnings.len(),
            real_warnings[0].line,
            real_warnings[0].message
        ));
    }
    outcome.value
}

#[inline]
fn strip_ascii_prefix_icase<'a>(s: &'a str, prefix: &[u8]) -> Option<&'a str> {
    if s.as_bytes()
        .get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
    {
        s.get(prefix.len()..)
    } else {
        None
    }
}

fn split_lines_any(s: &str) -> impl Iterator<Item = &str> {
    let bytes = s.as_bytes();
    let len = bytes.len();
    let mut pos = 0usize;
    std::iter::from_fn(move || {
        if pos >= len {
            return None;
        }
        let start = pos;
        while pos < len && bytes[pos] != b'\n' && bytes[pos] != b'\r' {
            pos += 1;
        }
        let line = &s[start..pos];
        if pos < len {
            if bytes[pos] == b'\r' && bytes.get(pos + 1) == Some(&b'\n') {
                pos += 2;
            } else {
                pos += 1;
            }
        }
        Some(line)
    })
}

#[allow(clippy::too_many_lines)]
fn parse_ssa_codec_private(decoded_priv: &[u8], warnings: &mut Vec<String>) -> ScriptFile {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum PrivSec {
        None,
        ScriptInfo,
        Styles,
        Events,
        Fonts,
        Graphics,
        Other,
    }
    let (cow, _) = ass_core::decode_bytes_cow(decoded_priv);
    let body = cow.strip_prefix('\u{FEFF}').unwrap_or(cow.as_ref());
    let mut script = ScriptFile::new_default();
    let mut is_v4_plus = false;
    let mut parsed_styles: Vec<ass_core::AssStyle> = Vec::new();
    let mut style_format: Vec<String> = Vec::new();
    let mut parsed_events: Vec<ass_core::AssEvent> = Vec::new();
    let mut event_format: Vec<String> = Vec::new();

    let mut sec = PrivSec::None;
    let mut info_sec = ass_core::KeyValueSection {
        header: "[Script Info]".to_owned(),
        entries: Vec::new(),
    };
    let mut has_info = false;
    let mut extra_sections: Vec<ass_core::Section> = Vec::new();

    for (idx, line) in split_lines_any(body).enumerate() {
        let line_no = idx + 1;
        let trimmed = line.trim();
        let in_uuencoded = matches!(sec, PrivSec::Fonts | PrivSec::Graphics);
        if trimmed.starts_with('[')
            && trimmed.ends_with(']')
            && (!in_uuencoded
                || trimmed.eq_ignore_ascii_case("[Script Info]")
                || trimmed.eq_ignore_ascii_case("[V4 Styles]")
                || trimmed.eq_ignore_ascii_case("[V4+ Styles]")
                || trimmed.eq_ignore_ascii_case("[Events]")
                || trimmed.eq_ignore_ascii_case("[Fonts]")
                || trimmed.eq_ignore_ascii_case("[Graphics]")
                || trimmed.bytes().any(|b| b.is_ascii_lowercase() || b == b' '))
        {
            if trimmed.eq_ignore_ascii_case("[Script Info]") {
                sec = PrivSec::ScriptInfo;
                has_info = true;
            } else if trimmed.eq_ignore_ascii_case("[V4 Styles]") {
                sec = PrivSec::Styles;
                is_v4_plus = false;
            } else if trimmed.eq_ignore_ascii_case("[V4+ Styles]") {
                sec = PrivSec::Styles;
                is_v4_plus = true;
            } else if trimmed.eq_ignore_ascii_case("[Events]") {
                sec = PrivSec::Events;
            } else if trimmed.eq_ignore_ascii_case("[Fonts]") {
                sec = PrivSec::Fonts;
                extra_sections.push(ass_core::Section::Fonts(ass_core::RawSection {
                    header: "[Fonts]".to_owned(),
                    lines: Vec::new(),
                }));
            } else if trimmed.eq_ignore_ascii_case("[Graphics]") {
                sec = PrivSec::Graphics;
                extra_sections.push(ass_core::Section::Graphics(ass_core::RawSection {
                    header: "[Graphics]".to_owned(),
                    lines: Vec::new(),
                }));
            } else {
                sec = PrivSec::Other;
            }
            continue;
        }

        match sec {
            PrivSec::None | PrivSec::Other => {}
            PrivSec::Fonts => {
                if let Some(ass_core::Section::Fonts(raw)) = extra_sections.last_mut() {
                    raw.lines.push(line.to_owned());
                }
            }
            PrivSec::Graphics => {
                if let Some(ass_core::Section::Graphics(raw)) = extra_sections.last_mut() {
                    raw.lines.push(line.to_owned());
                }
            }
            PrivSec::ScriptInfo => {
                if trimmed.is_empty() {
                    info_sec.entries.push(ass_core::KeyValueEntry::Blank);
                } else if trimmed.starts_with(';') || trimmed.starts_with("!:") {
                    info_sec
                        .entries
                        .push(ass_core::KeyValueEntry::Comment(line.to_owned()));
                } else if let Some((k, v)) = line.split_once(':') {
                    let key = k.trim();
                    let val = v.trim();
                    let upgraded = if key.eq_ignore_ascii_case("ScriptType") {
                        "v4.00+".to_owned()
                    } else {
                        val.to_owned()
                    };
                    info_sec.entries.push(ass_core::KeyValueEntry::KeyValue {
                        key: key.to_owned(),
                        separator: ": ".to_owned(),
                        value: upgraded,
                    });
                } else {
                    info_sec
                        .entries
                        .push(ass_core::KeyValueEntry::Raw(line.to_owned()));
                }
            }
            PrivSec::Styles => {
                if trimmed.is_empty() || trimmed.starts_with(';') {
                    continue;
                }
                if let Some(rest) = strip_ascii_prefix_icase(trimmed, b"Format:") {
                    style_format = rest
                        .split(',')
                        .map(|s| s.trim().to_ascii_lowercase())
                        .collect();
                    continue;
                }
                if let Some(rest) = strip_ascii_prefix_icase(trimmed, b"Style:") {
                    let fields: Vec<&str> = rest.split(',').map(str::trim).collect();
                    let st = parse_ssa_style_fields(
                        &style_format,
                        &fields,
                        is_v4_plus,
                        line_no,
                        warnings,
                    );
                    parsed_styles.push(st);
                }
            }
            PrivSec::Events => {
                if trimmed.is_empty() || trimmed.starts_with(';') {
                    continue;
                }
                if let Some(rest) = strip_ascii_prefix_icase(trimmed, b"Format:") {
                    event_format = rest
                        .split(',')
                        .map(|s| s.trim().to_ascii_lowercase())
                        .collect();
                    continue;
                }
                let (is_comment, after_prefix) =
                    if let Some(rest) = strip_ascii_prefix_icase(trimmed, b"Dialogue:") {
                        (false, rest.trim_start())
                    } else if let Some(rest) = strip_ascii_prefix_icase(trimmed, b"Comment:") {
                        (true, rest.trim_start())
                    } else {
                        continue;
                    };
                let ev = parse_ssa_event_fields(&event_format, is_comment, after_prefix);
                parsed_events.push(ev);
            }
        }
    }

    if has_info {
        *script.ensure_script_info_mut() = info_sec;
    }
    if !parsed_styles.is_empty() {
        let styles_sec = script.ensure_styles_section_mut();
        styles_sec.entries.clear();
        for (i, st) in parsed_styles.into_iter().enumerate() {
            styles_sec.insert_style(i, st);
        }
    }
    if !parsed_events.is_empty() {
        let events_sec = script.ensure_events_section_mut();
        events_sec.reserve_entries(parsed_events.len());
        for ev in parsed_events {
            events_sec.push_event(ev);
        }
    }
    if !extra_sections.is_empty() {
        script.sections.extend(extra_sections);
    }
    script
}

fn parse_ssa_event_fields(format: &[String], is_comment: bool, after_prefix: &str) -> AssEvent {
    const DEFAULT_COLS: &[&str] = &[
        "layer", "start", "end", "style", "name", "marginl", "marginr", "marginv", "effect", "text",
    ];
    let cols_len = if format.is_empty() {
        DEFAULT_COLS.len()
    } else {
        format.len()
    };
    let mut ev = AssEvent::dialogue(AssTime::ZERO, AssTime::ZERO, "");
    if is_comment {
        ev.set_kind(ass_core::EventKind::Comment);
    }
    for (i, val) in after_prefix.splitn(cols_len.max(1), ',').enumerate() {
        let col = if format.is_empty() {
            DEFAULT_COLS.get(i).copied()
        } else {
            format.get(i).map(String::as_str)
        };
        let Some(col) = col else {
            break;
        };
        let t = val.trim();
        match col {
            "marked" => {
                let layer_str = strip_ascii_prefix_icase(t, b"marked=").map_or(t, str::trim);
                if let Ok(v) = layer_str.parse::<i32>() {
                    ev.set_layer(v);
                }
            }
            "layer" => {
                if let Ok(v) = t.parse::<i32>() {
                    ev.set_layer(v);
                }
            }
            "start" => {
                if let Some(ts) = AssTime::parse_ass(t) {
                    ev.set_start(ts);
                }
            }
            "end" => {
                if let Some(ts) = AssTime::parse_ass(t) {
                    ev.set_end(ts);
                }
            }
            "style" => ev.set_style(t),
            "name" | "actor" => ev.set_name(t),
            "marginl" => {
                if let Ok(v) = t.parse::<i32>() {
                    ev.set_margin_l(v);
                }
            }
            "marginr" => {
                if let Ok(v) = t.parse::<i32>() {
                    ev.set_margin_r(v);
                }
            }
            "marginv" => {
                if let Ok(v) = t.parse::<i32>() {
                    ev.set_margin_v(v);
                }
            }
            "effect" => ev.set_effect(t),
            "text" => ev.set_text(val),
            _ => {}
        }
    }
    ev
}

#[allow(clippy::too_many_lines)]
fn parse_ssa_style_fields(
    format: &[String],
    fields: &[&str],
    is_v4_plus: bool,
    line_no: usize,
    warnings: &mut Vec<String>,
) -> ass_core::AssStyle {
    let mut style = ass_core::AssStyle::default();
    let default_cols: &[&str] = &[
        "name",
        "fontname",
        "fontsize",
        "primarycolour",
        "secondarycolour",
        "tertiarycolour",
        "backcolour",
        "bold",
        "italic",
        "borderstyle",
        "outline",
        "shadow",
        "alignment",
        "marginl",
        "marginr",
        "marginv",
        "alphalevel",
        "encoding",
    ];
    let get_col = |i: usize| -> Option<&str> {
        if format.is_empty() {
            default_cols.get(i).copied()
        } else {
            format.get(i).map(String::as_str)
        }
    };
    let has_outline_col = !format.is_empty() && format.iter().any(|c| c == "outlinecolour");
    let has_back_col = format.is_empty() || format.iter().any(|c| c == "backcolour");

    let mut alpha_level: Option<u8> = None;
    for (i, &val) in fields.iter().enumerate() {
        if get_col(i) == Some("alphalevel")
            && let Ok(a) = val.parse::<i32>()
        {
            #[allow(clippy::cast_sign_loss, clippy::cast_possible_truncation)]
            {
                alpha_level = Some(a.clamp(0, 255) as u8);
            }
        }
    }

    let mut saw_nonzero_tertiary = false;
    for (i, &val) in fields.iter().enumerate() {
        let Some(col) = get_col(i) else {
            break;
        };
        match col {
            "name" => style.set_name(val),
            "fontname" => style.set_fontname(val),
            "fontsize" => {
                if let Ok(v) = val.parse::<f64>()
                    && v.is_finite()
                {
                    style.set_fontsize(v);
                } else {
                    warnings.push(format!(
                        "SSA CodecPrivate line {line_no}: invalid Fontsize `{val}`"
                    ));
                }
            }
            "primarycolour" => style.set_primary_colour(ssa_color_to_ass(val, alpha_level)),
            "secondarycolour" => style.set_secondary_colour(ssa_color_to_ass(val, alpha_level)),
            "outlinecolour" => style.set_outline_colour(ssa_color_to_ass(val, alpha_level)),
            "tertiarycolour" => {
                let converted = ssa_color_to_ass(val, alpha_level);
                let is_zero = val.trim() == "0" || val.trim().eq_ignore_ascii_case("&H0");
                if !has_outline_col && (!has_back_col || !is_zero) {
                    style.set_outline_colour(converted);
                    if !is_zero {
                        saw_nonzero_tertiary = true;
                    }
                }
            }
            "backcolour" => {
                let converted = ssa_color_to_ass(val, alpha_level);
                if !has_outline_col && !saw_nonzero_tertiary {
                    style.set_outline_colour(converted.clone());
                }
                style.set_back_colour(converted);
            }
            "bold" => {
                if let Ok(v) = val.parse::<i32>() {
                    style.set_bold(if v == 0 { 0 } else { -1 });
                }
            }
            "italic" => {
                if let Ok(v) = val.parse::<i32>() {
                    style.set_italic(if v == 0 { 0 } else { -1 });
                }
            }
            "underline" => {
                if let Ok(v) = val.parse::<i32>() {
                    style.set_underline(if v == 0 { 0 } else { -1 });
                }
            }
            "strikeout" => {
                if let Ok(v) = val.parse::<i32>() {
                    style.set_strike_out(if v == 0 { 0 } else { -1 });
                }
            }
            "scalex" => {
                if let Ok(v) = val.parse::<f64>()
                    && v.is_finite()
                {
                    style.set_scale_x(v);
                }
            }
            "scaley" => {
                if let Ok(v) = val.parse::<f64>()
                    && v.is_finite()
                {
                    style.set_scale_y(v);
                }
            }
            "spacing" => {
                if let Ok(v) = val.parse::<f64>()
                    && v.is_finite()
                {
                    style.set_spacing(v);
                }
            }
            "angle" => {
                if let Ok(v) = val.parse::<f64>()
                    && v.is_finite()
                {
                    style.set_angle(v);
                }
            }
            "borderstyle" => {
                if let Ok(v) = val.parse::<i32>() {
                    style.set_border_style(v);
                }
            }
            "outline" => {
                if let Ok(v) = val.parse::<f64>()
                    && v.is_finite()
                {
                    style.set_outline(v);
                }
            }
            "shadow" => {
                if let Ok(v) = val.parse::<f64>()
                    && v.is_finite()
                {
                    style.set_shadow(v);
                }
            }
            "alignment" => {
                if let Ok(v) = val.parse::<i32>() {
                    style.set_alignment(if is_v4_plus {
                        v
                    } else {
                        ssa_to_ass_alignment(v)
                    });
                }
            }
            "marginl" => {
                if let Ok(v) = val.parse::<i32>() {
                    style.set_margin_l(v);
                }
            }
            "marginr" => {
                if let Ok(v) = val.parse::<i32>() {
                    style.set_margin_r(v);
                }
            }
            "marginv" => {
                if let Ok(v) = val.parse::<i32>() {
                    style.set_margin_v(v);
                }
            }
            "encoding" => {
                if let Ok(v) = val.parse::<i32>() {
                    style.set_encoding(v);
                }
            }
            _ => {}
        }
    }
    style
}

#[allow(clippy::too_many_lines)]
fn build_ass_script(
    info: &TrackInfo,
    extra_privs: &[(SubtitleCodec, Vec<u8>, Vec<ContentEncodingInfo>)],
    packets: &[RawSubPacket],
    warnings: &mut Vec<String>,
) -> ScriptFile {
    let mut script = if let Some(ref priv_bytes) = info.codec_private {
        match apply_content_encodings_with_scope(info.number, priv_bytes, &info.encodings, 2) {
            Ok(decoded_priv) => {
                parse_codec_private_script(&info.subtitle_codec, &decoded_priv, warnings)
            }
            Err(e) => {
                warnings.push(format!("could not decode track CodecPrivate: {e}"));
                ScriptFile::new_default()
            }
        }
    } else {
        warnings.push(
            "the track has no CodecPrivate header; a default script header and style were used"
                .to_owned(),
        );
        ScriptFile::new_default()
    };

    for (seg_codec, priv_bytes, seg_encodings) in extra_privs {
        if let Ok(decoded) =
            apply_content_encodings_with_scope(info.number, priv_bytes, seg_encodings, 2)
        {
            let seg_script = parse_codec_private_script(seg_codec, &decoded, warnings);
            for st in seg_script.styles() {
                let exists = script
                    .styles()
                    .any(|cur| cur.name().eq_ignore_ascii_case(st.name()));
                if !exists {
                    let styles_sec = script.ensure_styles_section_mut();
                    let next_idx = styles_sec.style_count();
                    styles_sec.insert_style(next_idx, st.clone());
                }
            }
        }
    }

    let is_ssa = info.subtitle_codec == SubtitleCodec::Ssa;

    // Matroska ASS/SSA block payload format:
    // ReadOrder,Layer(or Marked=0),Style,Name,MarginL,MarginR,MarginV,Effect,Text
    let mut indexed_events: Vec<(i64, usize, AssEvent)> = Vec::with_capacity(packets.len());
    let mut malformed = 0usize;
    let mut first_malformed: Option<usize> = None;
    let mut bad_numbers = 0usize;
    let mut bad_utf8 = 0usize;
    for (seq, pkt) in packets.iter().enumerate() {
        let line = String::from_utf8_lossy(&pkt.payload);
        if matches!(line, std::borrow::Cow::Owned(_)) {
            bad_utf8 += 1;
        }
        let trimmed = line
            .trim_start_matches('\u{FEFF}')
            .trim_end_matches(['\r', '\n', '\0']);
        let mut fields = trimmed.splitn(9, ',');

        let start = ns_to_ass_time(pkt.start_ns);
        let end = ns_to_ass_time(pkt.start_ns.saturating_add(pkt.duration_ns.unwrap_or(0)));

        let (read_order, ev) = if let (
            Some(f0),
            Some(f1),
            Some(f2),
            Some(f3),
            Some(f4),
            Some(f5),
            Some(f6),
            Some(f7),
            Some(f8),
        ) = (
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
        ) {
            let mut numeric_ok = true;
            let layer = if is_ssa {
                let f1 = f1.trim();
                if let Some(marked) = f1
                    .strip_prefix("Marked=")
                    .or_else(|| f1.strip_prefix("marked="))
                {
                    if marked.trim().parse::<i32>().is_err() {
                        numeric_ok = false;
                    }
                    0
                } else {
                    f1.parse::<i32>().unwrap_or_else(|_| {
                        numeric_ok = false;
                        0
                    })
                }
            } else {
                f1.trim().parse::<i32>().unwrap_or_else(|_| {
                    numeric_ok = false;
                    0
                })
            };
            let mut num = |raw: &str| {
                raw.trim().parse::<i32>().unwrap_or_else(|_| {
                    numeric_ok = false;
                    0
                })
            };
            let margin_l = num(f4);
            let margin_r = num(f5);
            let margin_v = num(f6);
            let ro = f0.trim().parse::<i64>().unwrap_or_else(|_| {
                numeric_ok = false;
                i64::try_from(seq).unwrap_or(0)
            });
            if !numeric_ok {
                bad_numbers += 1;
            }
            let text = if f8.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0) {
                clean_text_newlines_and_nuls(f8)
            } else {
                f8.to_owned()
            };
            let mut ev = AssEvent::dialogue(start, end, text);
            ev.set_layer(layer);
            ev.set_style(f2);
            ev.set_name(f3);
            ev.set_margin_l(margin_l);
            ev.set_margin_r(margin_r);
            ev.set_margin_v(margin_v);
            ev.set_effect(f7);
            (ro, ev)
        } else {
            malformed += 1;
            first_malformed.get_or_insert(seq);
            let text = if trimmed.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0) {
                clean_text_newlines_and_nuls(trimmed)
            } else {
                trimmed.to_owned()
            };
            (
                i64::try_from(seq).unwrap_or(0),
                AssEvent::dialogue(start, end, text),
            )
        };
        indexed_events.push((read_order, seq, ev));
    }

    if malformed > 0 {
        warnings.push(format!(
            "{malformed} block(s) did not have the 9 ASS fields and were imported as plain text (first at block {})",
            first_malformed.map_or(0, |i| i + 1)
        ));
    }
    if bad_numbers > 0 {
        warnings.push(format!(
            "{bad_numbers} block(s) had a non-numeric ReadOrder/Layer/Margin field; 0 (or the block order) was used"
        ));
    }
    if bad_utf8 > 0 {
        warnings.push(format!(
            "{bad_utf8} block(s) contained invalid UTF-8 that was replaced with U+FFFD"
        ));
    }

    indexed_events.sort_by_key(|&(ro, seq, _)| (ro, seq));
    let events_sec = script.ensure_events_section_mut();
    events_sec.reserve_entries(indexed_events.len());
    for (_, _, ev) in indexed_events {
        events_sec.push_event(ev);
    }
    script
}

/// Converts raw SRT / `WebVTT` packets into an `ass_core::ScriptFile`.
///
/// When `text_transform` is `None`, preserves raw cue text (only normalizing line breaks to `\N`
/// and stripping NUL bytes). When `text_transform` is `Some`, invokes it directly on the trimmed
/// UTF-8 cue text so callers like `mkv-import` can convert HTML->ASS tags in a single pass.
fn build_text_script<F: FnMut(&str, &SubtitleCodec, &mut String)>(
    packets: Vec<RawSubPacket>,
    codec: &SubtitleCodec,
    mut text_transform: Option<&mut F>,
    warnings: &mut Vec<String>,
) -> ScriptFile {
    let mut script = ScriptFile::new_default();
    let events_sec = script.ensure_events_section_mut();
    events_sec.reserve_entries(packets.len());
    let mut empty = 0usize;
    let mut bad_utf8 = 0usize;

    for pkt in packets {
        let mut s = match String::from_utf8(pkt.payload) {
            Ok(valid) => valid,
            Err(e) => {
                bad_utf8 += 1;
                String::from_utf8_lossy(e.as_bytes()).into_owned()
            }
        };

        if s.starts_with('\u{FEFF}') {
            let trimmed_len = s.trim_start_matches('\u{FEFF}').len();
            let prefix_len = s.len() - trimmed_len;
            s.drain(..prefix_len);
        }
        while s.ends_with(['\r', '\n', '\0']) {
            s.pop();
        }
        if s.is_empty() {
            empty += 1;
            continue;
        }

        let start = ns_to_ass_time(pkt.start_ns);
        let end = ns_to_ass_time(pkt.start_ns.saturating_add(pkt.duration_ns.unwrap_or(0)));

        if let Some(transform) = text_transform.as_deref_mut() {
            let mut out = String::with_capacity(s.len() + 16);
            transform(&s, codec, &mut out);
            events_sec.push_event(AssEvent::dialogue(start, end, out));
        } else if s.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0) {
            let cleaned = clean_text_newlines_and_nuls(&s);
            events_sec.push_event(AssEvent::dialogue(start, end, cleaned));
        } else {
            // Zero-copy fast path: move `s` directly when no `\r`, `\n`, or `\0` is present.
            events_sec.push_event(AssEvent::dialogue(start, end, s));
        }
    }
    if empty > 0 {
        warnings.push(format!("{empty} empty subtitle block(s) were skipped"));
    }
    if bad_utf8 > 0 {
        warnings.push(format!(
            "{bad_utf8} block(s) contained invalid UTF-8 that was replaced with U+FFFD"
        ));
    }

    script
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pkt(start_ms: u64, payload: &[u8]) -> RawSubPacket {
        RawSubPacket {
            start_ns: u128::from(start_ms) * 1_000_000,
            duration_ns: Some(1_000_000_000),
            payload: payload.to_vec(),
        }
    }

    fn track(codec: SubtitleCodec) -> TrackInfo {
        TrackInfo {
            number: 1,
            track_type: crate::tracks::TrackType::Subtitle,
            codec_id: "S_TEXT/ASS".to_owned(),
            subtitle_codec: codec,
            language: None,
            language_bcp47: None,
            name: None,
            is_default: false,
            is_forced: false,
            codec_private: None,
            encodings: Vec::new(),
        }
    }

    #[test]
    fn ass_blocks_with_bad_fields_produce_warnings() {
        let packets = [
            pkt(0, b"0,0,Default,,0,0,0,,fine"),
            pkt(1000, b"x,y,Default,,0,0,0,,bad numbers"),
            pkt(2000, b"too,few"),
            pkt(3000, b"3,0,Default,,0,0,0,,bad \xFF utf8"),
        ];
        let mut warnings = Vec::new();
        let script = build_ass_script(&track(SubtitleCodec::Ass), &[], &packets, &mut warnings);
        assert_eq!(script.events().count(), 4);
        let joined = warnings.join("\n");
        assert!(joined.contains("no CodecPrivate"), "{joined}");
        assert!(
            joined.contains(
                "did not have the 9 ASS fields and were imported as plain text (first at block 3)"
            ),
            "{joined}"
        );
        assert!(joined.contains("non-numeric"), "{joined}");
        assert!(joined.contains("invalid UTF-8"), "{joined}");
    }

    #[test]
    fn clean_ass_blocks_only_warn_about_missing_header() {
        let mut info = track(SubtitleCodec::Ass);
        info.codec_private = Some(
            b"[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n"
                .to_vec(),
        );
        let mut warnings = Vec::new();
        let _ = build_ass_script(
            &info,
            &[],
            &[pkt(0, b"0,0,Default,,0,0,0,,ok")],
            &mut warnings,
        );
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    #[test]
    fn empty_text_blocks_are_counted_not_dropped_silently() {
        let packets = vec![pkt(0, b"hello"), pkt(1000, b""), pkt(2000, b"\n")];
        let mut warnings = Vec::new();
        let script = build_text_script(
            packets,
            &SubtitleCodec::Srt,
            None::<&mut fn(&str, &SubtitleCodec, &mut String)>,
            &mut warnings,
        );
        assert_eq!(script.events().count(), 1);
        assert_eq!(warnings, vec!["2 empty subtitle block(s) were skipped"]);
    }

    #[test]
    fn text_blocks_strip_leading_utf8_bom() {
        let packets = vec![
            pkt(0, "\u{FEFF}<i>Hello</i>".as_bytes()),
            pkt(1000, "\u{FEFF}".as_bytes()),
        ];
        let mut warnings = Vec::new();
        let script = build_text_script(
            packets,
            &SubtitleCodec::Srt,
            None::<&mut fn(&str, &SubtitleCodec, &mut String)>,
            &mut warnings,
        );
        assert_eq!(script.events().count(), 1);
        assert_eq!(script.events().next().expect("ev").text(), "<i>Hello</i>");
        assert_eq!(warnings, vec!["1 empty subtitle block(s) were skipped"]);
    }

    #[test]
    fn missing_duration_fill_handles_out_of_order_packets() {
        let mut packets = vec![
            RawSubPacket {
                start_ns: 2_000_000_000,
                duration_ns: None,
                payload: b"later".to_vec(),
            },
            RawSubPacket {
                start_ns: 1_000_000_000,
                duration_ns: None,
                payload: b"earlier".to_vec(),
            },
            RawSubPacket {
                start_ns: 2_500_000_000,
                duration_ns: Some(500_000_000),
                payload: b"third".to_vec(),
            },
        ];
        fill_missing_durations(&mut packets);
        assert_eq!(packets[0].duration_ns, Some(500_000_000));
        assert_eq!(packets[1].duration_ns, Some(1_000_000_000));
    }

    #[test]
    fn ass_strips_interior_nuls_and_normalizes_malformed_newlines() {
        let mut info = track(SubtitleCodec::Ass);
        info.codec_private = Some(
            b"[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n"
                .to_vec(),
        );
        let packets = [
            pkt(0, b"0,0,Default,,0,0,0,,hel\0lo\r\nworld"),
            pkt(1000, b"malformed\r\nline\0here"),
        ];
        let mut warnings = Vec::new();
        let script = build_ass_script(&info, &[], &packets, &mut warnings);
        let texts: Vec<_> = script.events().map(AssEvent::text).collect();
        assert_eq!(texts, vec![r"hello\Nworld", r"malformed\Nlinehere"]);
    }

    #[test]
    fn ssa_codec_private_handles_multibyte_utf8_at_prefix_slice_boundaries() {
        // `Style:Đề,...` previously panicked at byte index 7 in `trimmed[..7].eq_ignore_ascii_case("Format:")`
        // because `'Đ'` occupies bytes 6..8.
        let ssa_priv = concat!(
            "[Script Info]\nScriptType: v4.00\n\n",
            "[V4 Styles]\n",
            "Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, TertiaryColour, BackColour, Bold, Italic, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, AlphaLevel, Encoding\n",
            "Style:Đề,Arial,20,16777215,0,0,0,0,0,1,2,2,2,10,10,10,0,1\n",
            "Style:音楽,Arial,20,16777215,0,0,0,0,0,1,2,2,2,10,10,10,0,1\n",
            "Đề:ignored\n",
            "[Events]\n",
            "Format: Marked, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n",
            "Dialogue:Marked=0,0:00:01.00,0:00:02.00,Đề,,0,0,0,,Line 1\n",
            "Dialogue:Đề,0:00:02.00,0:00:03.00,Đề,,0,0,0,,Line 2\n",
            "Comment:Đề,0:00:03.00,0:00:04.00,Đề,,0,0,0,,Commented\n",
            "音楽:ignored\n",
        );
        let mut info = track(SubtitleCodec::Ssa);
        info.codec_private = Some(ssa_priv.as_bytes().to_vec());
        let packets = [pkt(0, b"1,Marked=\xC4\x90\xE1\xBB\x81,Default,,0,0,0,,Pkt")];
        let mut warnings = Vec::new();
        let script = build_ass_script(&info, &[], &packets, &mut warnings);
        assert!(script.styles().any(|s| s.name() == "Đề"));
        assert!(script.styles().any(|s| s.name() == "音楽"));
        assert_eq!(script.events().count(), 4);
    }

    #[test]
    fn malformed_ebml_oversized_child_and_nested_unknown_size_are_rejected_without_hang() {
        use std::io::Cursor;

        // 1. Unknown Cluster child whose declared size overflows cluster limit -> MalformedEbml.
        // Element 0xEC (Void) ID=0xEC, VINT size 100 (0x80 | 100 = 0xE4), limit smaller than data_pos + 100.
        let raw_cluster = vec![
            0xEC, 0xE4, // Void size 100
            0x00, 0x00, 0x00, 0x00, // truncated payload (< 100 bytes), limit = 6
        ];
        // Test CLUSTER_TIMESTAMP overflowing container limit (limit = 4, data_pos = 2, sz = 4 -> 6 > 4).
        let raw_ts = vec![0xE7, 0x84, 0x00, 0x01, 0x02, 0x03];
        let mut table = TrackPacketTable::new(vec![], &HashMap::new());
        let mut ebml_ts = EbmlReader::new(Cursor::new(&raw_ts)).expect("ebml ts");
        let err_ts =
            scan_cluster(&mut ebml_ts, Some(4), 6, 1_000_000, &mut table, None, None).unwrap_err();
        assert!(matches!(err_ts, MkvError::MalformedEbml(_)), "{err_ts:?}");

        // Test Void overflowing cluster limit -> checked_skip_bounded rejects cleanly.
        let mut ebml_void = EbmlReader::new(Cursor::new(&raw_cluster)).expect("ebml void");
        let err_void = scan_cluster(
            &mut ebml_void,
            Some(6),
            6,
            1_000_000,
            &mut table,
            None,
            None,
        )
        .unwrap_err();
        assert!(
            matches!(err_void, MkvError::MalformedEbml(_)),
            "{err_void:?}"
        );

        // 2. Nested unknown-size element inside skip_unknown_size_element -> returns MalformedEbml immediately (no infinite loop).
        // Void (0xEC) with unknown size (0xFF) followed by trailing bytes.
        let nested_unknown = vec![0xEC, 0xFF, 0x00, 0x00];
        let mut ebml_nested = EbmlReader::new(Cursor::new(&nested_unknown)).expect("ebml nested");
        let err_nested = skip_unknown_size_element(&mut ebml_nested, 4).unwrap_err();
        assert!(
            matches!(err_nested, MkvError::MalformedEbml(_)),
            "{err_nested:?}"
        );
    }
}
