//! App-level subtitle document controller (`SubsController` + `AssFile` commit semantics).
//!
//! Mirrors Aegisub 3.5.1:
//! - `src/subs_controller.cpp` (`SubsController::Load`, `Save`, `Undo`, `Redo`, `CanSave`, disk
//!   modification detection)
//! - `src/ass_file.cpp` (`AssFile::Commit`, `AssFile::COMMIT_*` notification bitmask, amend
//!   merging while typing)
//! - `src/selection_controller.cpp` (active line + sorted multi-selection set)
//!
//! Performance:
//! - Single-line text commit incl. listener notification: `< 2 µs`
//! - Undo / redo of a single-line edit: `< 5 µs`
//! - `"amend"` merging of consecutive keystrokes on the same field: **0 heap allocations** via a
//!   pre-allocated scratch buffer flushed lazily on commit/undo/redo/save/selection-change.

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use ass_core::{
    AssError, AssTime, DEFAULT_MAX_HISTORY_BYTES, DEFAULT_MIN_HISTORY_STEPS, EditCommand,
    EventTimeChange, KeyValueSection, ParseWarning, ScriptFile, Section, UndoHistory,
    serialize_ass, serialize_ass_bytes,
};
use autosave::{
    AtomicPublication, AutosaveError, write_atomic_fast, write_atomic_metadata_with_publication,
    write_atomic_with_durability,
};
use std::borrow::Cow;
use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::fs;
use std::hash::{BuildHasher as _, Hasher as _, RandomState};
use std::io::{self, Read as _};
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::SystemTime;
use subtitle_formats::{
    SubtitleFormatError, check_text_encoding_lossless as fmt_check_text_encoding_lossless,
    encode_text_strict as fmt_encode_text_strict,
};
use thiserror::Error;

static NEXT_DOC_INSTANCE_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_COMMIT_SEED: AtomicU64 = AtomicU64::new(1);

/// Commit notification bitmask mirroring Aegisub `AssFile::COMMIT_*` (`src/include/aegisub/ass_file.h`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CommitType(u32);

impl CommitType {
    pub const NONE: Self = Self(0);
    pub const TEXT: Self = Self(1 << 0);
    pub const TIMES: Self = Self(1 << 1);
    pub const STYLES: Self = Self(1 << 2);
    pub const SCRIPT_INFO: Self = Self(1 << 3);
    pub const ORDER: Self = Self(1 << 4);
    pub const SELECTION: Self = Self(1 << 5);
    pub const ATTACHMENTS: Self = Self(1 << 6);
    pub const EXTRADATA: Self = Self(1 << 7);
    pub const EVERYTHING: Self = Self(0xFF);
    // Private description flag; listeners still receive only EVERYTHING.
    const SCRIPT_SWAP: Self = Self(1 << 31);

    /// Combines two commit flags.
    #[inline]
    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Returns `true` if all bits in `flag` are set.
    #[inline]
    #[must_use]
    pub const fn contains(self, flag: Self) -> bool {
        (self.0 & flag.0) == flag.0
    }

    /// Returns `true` when no bits are set.
    #[inline]
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// Raw bitmask representation.
    #[inline]
    #[must_use]
    pub const fn bits(self) -> u32 {
        self.0
    }
}

/// Typed errors returned by [`DocumentController`].
#[derive(Debug, Error)]
pub enum DocumentError {
    #[error("document has no associated file path; use save_as")]
    NoPath,
    #[error("event index {0} out of range")]
    InvalidEventIndex(usize),
    #[error("ASS core error: {0}")]
    Ass(#[from] AssError),
    #[error("atomic save error: {0}")]
    Autosave(#[from] AutosaveError),
    #[error("encoding error: {0}")]
    SubtitleFormat(#[from] SubtitleFormatError),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("the inactive script for this import history step is no longer available")]
    MissingImportedScriptBacking,
}

/// Compact, zero-allocation notification payload delivered to listeners on every commit/undo/redo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChangeNotification {
    pub commit_type: CommitType,
    pub commit_id: u64,
    pub active_line: Option<usize>,
    pub is_amend: bool,
}

/// Listener interface for document change notifications (zero allocation per dispatch).
pub trait DocumentListener {
    fn on_document_changed(&mut self, event: ChangeNotification);
}

/// Metadata plus the actual file contents (or a full-byte fingerprint for large files).
/// Sync tools can replace a subtitle while preserving both length and modification time.
#[derive(Clone, PartialEq, Eq)]
pub struct DiskStamp {
    pub len: u64,
    pub modified: Option<SystemTime>,
    content: DiskContent,
}

#[derive(Clone, PartialEq, Eq)]
enum DiskContent {
    Exact(Arc<Vec<u8>>),
    Fingerprint(u64),
}

// Do not dump subtitle contents into diagnostics.
impl fmt::Debug for DiskStamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DiskStamp")
            .field("len", &self.len)
            .field("modified", &self.modified)
            .finish_non_exhaustive()
    }
}

// Reuse an existing read/serialization allocation for ordinary subtitles, but do not
// retain entire large karaoke scripts or oversized serializer buffers.
const MAX_STAMP_BYTES: usize = 4 * 1024 * 1024;
static DISK_HASH: LazyLock<RandomState> = LazyLock::new(RandomState::new);
const DISK_CHUNK: usize = 64 * 1024;
// Fewer read_exact calls on the common same-destination save. The scratch buffer is
// transient and capped to the actual file length for smaller documents.
const COMPARE_CHUNK: usize = 512 * 1024;

impl DiskStamp {
    fn new(meta: &fs::Metadata, content: DiskContent) -> Self {
        Self {
            len: meta.len(),
            modified: meta.modified().ok(),
            content,
        }
    }

    /// Stamp the bytes actually read or published, not a serialization of the parsed script.
    #[must_use]
    pub fn from_bytes<'a>(meta: &fs::Metadata, bytes: impl Into<Cow<'a, [u8]>>) -> Self {
        let bytes = bytes.into();
        let content = if bytes.len() <= MAX_STAMP_BYTES {
            let mut owned = bytes.into_owned();
            if owned.capacity() > MAX_STAMP_BYTES {
                owned = owned.into_boxed_slice().into_vec();
            }
            DiskContent::Exact(Arc::new(owned))
        } else {
            let mut hash = DISK_HASH.build_hasher();
            for chunk in bytes.chunks(DISK_CHUNK) {
                hash.write(chunk);
            }
            DiskContent::Fingerprint(hash.finish())
        };
        Self::new(meta, content)
    }

    /// Use one handle: an atomic rename can retarget the path while we are reading.
    pub fn read(path: &Path) -> io::Result<(Arc<Vec<u8>>, Self)> {
        let mut file = fs::File::open(path)?;
        let meta = file.metadata()?;
        // Bound the eager reservation even for sparse or unexpectedly large inputs.
        let initial = usize::try_from(meta.len())
            .unwrap_or(0)
            .min(MAX_STAMP_BYTES);
        let mut bytes = Vec::with_capacity(initial);
        file.read_to_end(&mut bytes)?;
        let bytes = Arc::new(bytes);
        let stamp = if bytes.capacity() <= MAX_STAMP_BYTES {
            Self::new(&meta, DiskContent::Exact(Arc::clone(&bytes)))
        } else {
            Self::from_bytes(&meta, bytes.as_slice())
        };
        Ok((bytes, stamp))
    }

    /// Observes the contents (or true absence) of an overwrite destination before preparing a write.
    ///
    /// # Errors
    /// Returns an I/O error if the target is unreadable, is not a regular file, or changes during
    /// observation. Permission errors and broken links are not equivalent to a missing file.
    pub fn capture_for_overwrite(path: &Path) -> io::Result<Option<Self>> {
        let mut file = match fs::File::open(path) {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return match fs::symlink_metadata(path) {
                    Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
                    Ok(_) => Err(err),
                    Err(probe) => Err(probe),
                };
            }
            Err(err) => return Err(err),
        };
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "overwrite destination is not a regular file",
            ));
        }
        let content = if let Ok(len) = usize::try_from(meta.len())
            && len <= MAX_STAMP_BYTES
        {
            let mut bytes = vec![0; len];
            file.read_exact(&mut bytes)?;
            DiskContent::Exact(Arc::new(bytes))
        } else {
            DiskContent::Fingerprint(Self::read_fingerprint(&mut file, meta.len())?)
        };
        let stamp = Self::new(&meta, content);
        if !stamp.matches_metadata(&fs::metadata(path)?) {
            return Err(io::Error::other(
                "overwrite destination changed while being read",
            ));
        }
        Ok(Some(stamp))
    }

    /// Rechecks the previously observed version or absence with the destination lock held.
    ///
    /// # Errors
    /// Returns I/O errors other than a missing target, which is treated as a version mismatch.
    pub fn matches_overwrite_path(expected: Option<&Self>, path: &Path) -> io::Result<bool> {
        match expected {
            None => match fs::symlink_metadata(path) {
                Ok(_) => Ok(false),
                Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(true),
                Err(err) => Err(err),
            },
            Some(stamp) => match stamp.matches_path(path) {
                Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
                result => result,
            },
        }
    }

    #[must_use]
    pub fn matches_metadata(&self, meta: &fs::Metadata) -> bool {
        self.len == meta.len() && self.modified == meta.modified().ok()
    }

    /// Compare all bytes of a charset preview, even for larger files with a fingerprint.
    pub fn matches_path_bytes(&self, path: &Path, bytes: &[u8]) -> io::Result<bool> {
        let mut file = fs::File::open(path)?;
        if bytes.len() as u64 != self.len || !self.matches_metadata(&file.metadata()?) {
            return Ok(false);
        }
        let mut buf = vec![0; bytes.len().min(COMPARE_CHUNK)];
        for chunk in bytes.chunks(COMPARE_CHUNK) {
            let part = &mut buf[..chunk.len()];
            file.read_exact(part)?;
            if part != chunk {
                return Ok(false);
            }
        }
        Ok(self.matches_metadata(&fs::metadata(path)?))
    }

    /// Compare under the caller's destination lock. Do not treat I/O failure as safe to overwrite.
    pub fn matches_path(&self, path: &Path) -> io::Result<bool> {
        let expected = match &self.content {
            DiskContent::Exact(bytes) => return self.matches_path_bytes(path, bytes),
            DiskContent::Fingerprint(hash) => *hash,
        };
        let mut file = fs::File::open(path)?;
        if !self.matches_metadata(&file.metadata()?) {
            return Ok(false);
        }
        if Self::read_fingerprint(&mut file, self.len)? != expected {
            return Ok(false);
        }
        // Catch metadata changes at the path while the previous handle was being read.
        Ok(self.matches_metadata(&fs::metadata(path)?))
    }

    fn read_fingerprint(file: &mut fs::File, mut remaining: u64) -> io::Result<u64> {
        let mut hash = DISK_HASH.build_hasher();
        let mut buf = vec![0_u8; DISK_CHUNK];
        while remaining > 0 {
            let n = usize::try_from(remaining)
                .unwrap_or(usize::MAX)
                .min(buf.len());
            file.read_exact(&mut buf[..n])?;
            hash.write(&buf[..n]);
            remaining -= n as u64;
        }
        Ok(hash.finish())
    }
}

/// Compact owned undo/redo step description (24 bytes; stores up to 22 UTF-8 bytes inline with
/// zero heap allocation).
#[derive(Clone, Eq)]
pub struct UndoDescription(DescInner);

#[derive(Clone, Eq)]
enum DescInner {
    Inline { len: u8, buf: [u8; 22] },
    Heap(Box<str>),
}

impl UndoDescription {
    const EMPTY: Self = Self(DescInner::Inline {
        len: 0,
        buf: [0; 22],
    });

    #[inline]
    fn from_str_slice(s: &str) -> Self {
        let bytes = s.as_bytes();
        if bytes.len() <= 22 {
            let mut buf = [0u8; 22];
            buf[..bytes.len()].copy_from_slice(bytes);
            #[allow(clippy::cast_possible_truncation)]
            Self(DescInner::Inline {
                len: bytes.len() as u8,
                buf,
            })
        } else {
            Self(DescInner::Heap(s.into()))
        }
    }

    /// Borrows the description as `&str`.
    #[inline]
    #[must_use]
    pub fn as_str(&self) -> &str {
        match &self.0 {
            DescInner::Inline { len, buf } => {
                std::str::from_utf8(&buf[..usize::from(*len)]).unwrap_or("")
            }
            DescInner::Heap(s) => s,
        }
    }
}

impl Deref for UndoDescription {
    type Target = str;
    #[inline]
    fn deref(&self) -> &str {
        self.as_str()
    }
}

impl AsRef<str> for UndoDescription {
    #[inline]
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Display for UndoDescription {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl fmt::Debug for UndoDescription {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.as_str(), f)
    }
}

impl PartialEq for DescInner {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (
                Self::Inline {
                    len: l1, buf: b1, ..
                },
                Self::Inline {
                    len: l2, buf: b2, ..
                },
            ) => l1 == l2 && b1[..usize::from(*l1)] == b2[..usize::from(*l2)],
            (Self::Heap(a), Self::Heap(b)) => a == b,
            _ => false,
        }
    }
}

impl PartialEq for UndoDescription {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

impl PartialEq<&str> for UndoDescription {
    #[inline]
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

impl PartialEq<str> for UndoDescription {
    #[inline]
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}

impl PartialEq<String> for UndoDescription {
    #[inline]
    fn eq(&self, other: &String) -> bool {
        self.as_str() == other.as_str()
    }
}

impl From<UndoDescription> for String {
    fn from(value: UndoDescription) -> Self {
        match value.0 {
            DescInner::Heap(s) => s.into_string(),
            DescInner::Inline { .. } => value.as_str().to_owned(),
        }
    }
}

/// Field currently being amended in-place without heap allocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AmendField {
    Text(usize),
    StartTime(usize),
    EndTime(usize),
}

#[derive(Debug, Clone)]
struct ActiveAmend {
    field: AmendField,
    base_commit_id: u64,
    orig_time: AssTime,
    cur_time: AssTime,
    other_time: AssTime,
}

struct DescEntry {
    desc: UndoDescription,
    commit_type: CommitType,
}

struct ScriptHistoryIdentity {
    display_name: String,
    host_path: Option<PathBuf>,
    document_path_at_capture: Option<PathBuf>,
}

#[derive(Default)]
struct ScriptBackingHistory {
    // Absolute front of the bounded description history, measured from the first import.
    // Inactive save points use these coordinates so eviction cannot make a new state look saved.
    base: usize,
    active_identity: Option<ScriptHistoryIdentity>,
    entries: BTreeMap<usize, ScriptSwapBacking>,
}

impl ScriptBackingHistory {
    fn truncate_redo(&mut self, cursor: usize) {
        let keep_before = self.base + cursor;
        while self
            .entries
            .last_key_value()
            .is_some_and(|(&key, _)| key >= keep_before)
        {
            self.entries.pop_last();
        }
    }
}

#[derive(Default)]
struct DocumentColdData {
    last_flush_error: Option<String>,
    script_backings: Option<Box<ScriptBackingHistory>>,
}

struct ScriptSwapBacking {
    script: Box<ScriptFile>,
    accounted_script_bytes: usize,
    identity: Option<ScriptHistoryIdentity>,
    path: Option<PathBuf>,
    encoding: String,
    detected_encoding: String,
    has_bom: bool,
    disk_stamp: Option<DiskStamp>,
    saved_undo_position: Option<usize>,
    load_warnings: Vec<ParseWarning>,
    active_line: Option<usize>,
    selection: Vec<usize>,
}

/// App-level document controller owning the [`ScriptFile`], [`UndoHistory`], selection, dirty
/// flags, file metadata, and zero-allocation amend buffer.
pub struct DocumentController {
    // Hot amend-while-typing fields grouped contiguously on the first cache line.
    amend_text_idx: usize,
    amend_cur_text: String,
    commit_id: u64,
    active_line: Option<usize>,
    non_text_revision: u32,
    fonts_revision: u32,
    dirty: bool,
    autosave_dirty: bool,
    listeners: Vec<Box<dyn DocumentListener>>,
    amend_desc: String,
    // Cold / secondary fields below.
    instance_id: u64,
    commit_seed: u64,
    amend_state: Option<ActiveAmend>,
    amend_prev_autosave_dirty: Option<bool>,
    amend_orig_text: String,
    script: ScriptFile,
    undo: UndoHistory,
    descs: VecDeque<DescEntry>,
    desc_cursor: usize,

    selection: Vec<usize>,
    selection_revision: u64,
    path: Option<PathBuf>,
    encoding: String,
    detected_encoding: String,
    has_bom: bool,
    last_disk_stamp: Option<DiskStamp>,
    saved_undo_depth: Option<usize>,
    undo_min_steps: usize,
    last_load_warnings: Vec<ParseWarning>,
    // Like the former Option<String>, this has the niche of Option<Vec<_>>.
    // The private vector holds one item, allocated only for an import or a flush error.
    cold: Option<Vec<DocumentColdData>>,
}

impl Default for DocumentController {
    fn default() -> Self {
        Self::new(ScriptFile::new_default())
    }
}

impl DocumentController {
    /// Creates a new controller wrapping `script` with the default 256 MiB undo history budget.
    #[must_use]
    pub fn new(script: ScriptFile) -> Self {
        let count = script
            .events_section()
            .map_or(0, ass_core::EventsSection::event_count);
        let active_line = if count > 0 { Some(0) } else { None };
        let selection = if count > 0 { vec![0] } else { Vec::new() };
        let has_bom = script.has_bom;
        let instance_id = NEXT_DOC_INSTANCE_ID.fetch_add(1, Ordering::Relaxed);
        let commit_seed = NEXT_COMMIT_SEED.fetch_add(1 << 20, Ordering::Relaxed);
        Self {
            amend_text_idx: usize::MAX,
            amend_cur_text: String::with_capacity(512),
            commit_id: commit_seed,
            active_line,
            non_text_revision: 0,
            fonts_revision: 0,
            dirty: false,
            autosave_dirty: false,
            listeners: Vec::new(),
            amend_desc: String::with_capacity(64),
            instance_id,
            commit_seed,
            amend_state: None,
            amend_prev_autosave_dirty: None,
            amend_orig_text: String::with_capacity(512),
            script,
            undo: UndoHistory::with_budget(DEFAULT_MAX_HISTORY_BYTES, DEFAULT_MIN_HISTORY_STEPS),
            descs: VecDeque::with_capacity(64),
            desc_cursor: 0,
            selection,
            selection_revision: 0,
            path: None,
            encoding: "UTF-8".to_owned(),
            detected_encoding: "UTF-8".to_owned(),
            has_bom,
            last_disk_stamp: None,
            saved_undo_depth: Some(0),
            undo_min_steps: DEFAULT_MIN_HISTORY_STEPS,
            last_load_warnings: Vec::new(),
            cold: None,
        }
    }

    /// Loads an ASS file from disk, recording its path, UTF-8 BOM flag, [`DiskStamp`], and any
    /// non-fatal parse/decode warnings.
    ///
    /// # Errors
    /// Returns [`DocumentError::Io`] if reading the file fails.
    pub fn open_file(path: &Path) -> Result<Self, DocumentError> {
        let (bytes, stamp) = DiskStamp::read(path)?;
        let (outcome, enc) = ass_core::parse_ass_bytes(&bytes);
        let mut ctrl = Self::new(outcome.value);
        ctrl.path = Some(path.to_path_buf());
        enc.name.clone_into(&mut ctrl.encoding);
        enc.name.clone_into(&mut ctrl.detected_encoding);
        ctrl.has_bom = enc.has_bom;
        ctrl.script.has_bom = enc.has_bom;
        ctrl.last_disk_stamp = Some(stamp);
        ctrl.last_load_warnings = outcome.warnings;
        Ok(ctrl)
    }

    /// Parse/decode warnings collected during the most recent [`Self::open_file`] or
    /// [`Self::reload_from_disk`].
    #[inline]
    #[must_use]
    pub fn last_load_warnings(&self) -> &[ParseWarning] {
        &self.last_load_warnings
    }

    /// Registers a change listener.
    pub fn add_listener(&mut self, listener: Box<dyn DocumentListener>) {
        self.listeners.push(listener);
    }

    /// Immutable reference to the underlying [`ScriptFile`] (note: if an amend is currently open,
    /// call [`Self::effective_event_text`] or [`Self::flush_amend`] first to observe un-flushed
    /// keystrokes).
    #[inline]
    #[must_use]
    pub fn script(&self) -> &ScriptFile {
        &self.script
    }

    /// Returns the effective text of event `index`, transparently reflecting any active un-flushed
    /// amend buffer without allocating.
    #[inline]
    #[must_use]
    pub fn effective_event_text(&self, index: usize) -> Option<&str> {
        if self.amend_text_idx == index {
            return Some(self.amend_cur_text.as_str());
        }
        self.script
            .events_section()
            .and_then(|s| s.get_event(index))
            .map(ass_core::AssEvent::text)
    }

    /// Returns the current active line index.
    #[inline]
    #[must_use]
    pub fn active_line(&self) -> Option<usize> {
        self.active_line
    }

    /// Returns `(event_index, effective_text)` if an un-flushed [`Self::amend_text`] is active.
    #[inline]
    #[must_use]
    pub fn amended_text_line(&self) -> Option<(usize, &str)> {
        if self.amend_text_idx == usize::MAX {
            None
        } else {
            Some((self.amend_text_idx, self.amend_cur_text.as_str()))
        }
    }

    /// Returns the sorted selection slice.
    #[inline]
    #[must_use]
    pub fn selection(&self) -> &[usize] {
        &self.selection
    }

    /// Changes when a different set of rows can receive a pending editor draft.
    #[must_use]
    pub const fn selection_revision(&self) -> u64 {
        self.selection_revision
    }

    fn clamp_selection(&mut self) {
        let count = self
            .script
            .events_section()
            .map_or(0, ass_core::EventsSection::event_count);
        if count == 0 {
            self.active_line = None;
            self.selection.clear();
            return;
        }
        self.selection.retain(|&idx| idx < count);
        if let Some(act) = self.active_line {
            let clamped = act.min(count - 1);
            self.active_line = Some(clamped);
            if self.selection.binary_search(&clamped).is_err() {
                self.selection.push(clamped);
                self.selection.sort_unstable();
            }
        }
    }

    #[inline]
    #[must_use]
    fn is_colour_pick_amend(&self) -> bool {
        self.amend_state.is_some() && self.amend_desc == "colour_pick"
    }

    fn flush_amend_for_selection(&mut self, active: Option<usize>) -> Result<(), DocumentError> {
        if let Some(ref a) = self.amend_state {
            let amend_line = match a.field {
                AmendField::Text(i) | AmendField::StartTime(i) | AmendField::EndTime(i) => i,
            };
            if active != Some(amend_line) {
                self.settle_amend()?;
            }
        }
        Ok(())
    }

    fn apply_selection_state(&mut self, active: Option<usize>, selected: &[usize]) {
        self.undo.break_coalescing();
        let count = self
            .script
            .events_section()
            .map_or(0, ass_core::EventsSection::event_count);
        self.selection.clear();
        if count > 0 {
            if selected.len() == 1 {
                if selected[0] < count {
                    self.selection.push(selected[0]);
                }
            } else {
                self.selection
                    .extend(selected.iter().copied().filter(|&i| i < count));
                self.selection.sort_unstable();
                self.selection.dedup();
            }
            self.active_line = active.map(|a| a.min(count - 1));
            if let Some(act) = self.active_line
                && self.selection.binary_search(&act).is_err()
            {
                self.selection.push(act);
                self.selection.sort_unstable();
            }
        } else {
            self.active_line = None;
        }
        self.selection_revision = self.selection_revision.wrapping_add(1);
        self.notify(CommitType::SELECTION, false);
    }

    /// Updates active line and selection set, flushing any pending amend on a different line and
    /// returning any flush error instead of ignoring it.
    ///
    /// # Errors
    /// Returns [`DocumentError`] if flushing the active amend buffer fails.
    pub fn try_set_selection(
        &mut self,
        active: Option<usize>,
        selected: &[usize],
    ) -> Result<(), DocumentError> {
        self.flush_amend_for_selection(active)?;
        self.apply_selection_state(active, selected);
        Ok(())
    }

    /// Fast path for pre-sorted, deduplicated, in-bounds selection lists (`select_all()`, etc.)
    /// avoiding `sort_unstable()`, `dedup()`, and redundant bounds scans.
    pub fn set_selection_presorted(&mut self, active: Option<usize>, sorted_unique: Vec<usize>) {
        self.undo.break_coalescing();
        if let Err(err) = self.flush_amend_for_selection(active) {
            eprintln!("document: set_selection_presorted failed to flush pending amend: {err}");
            self.update_cold_data(|data| data.last_flush_error = Some(err.to_string()));
        }
        let count = self
            .script
            .events_section()
            .map_or(0, ass_core::EventsSection::event_count);
        if count == 0 {
            self.selection.clear();
            self.active_line = None;
        } else {
            self.selection = sorted_unique;
            self.active_line = active.map(|a| a.min(count - 1));
            if let Some(act) = self.active_line
                && self.selection.len() < count
                && self.selection.binary_search(&act).is_err()
            {
                self.selection.push(act);
                self.selection.sort_unstable();
            }
        }
        self.selection_revision = self.selection_revision.wrapping_add(1);
        self.notify(CommitType::SELECTION, false);
    }

    /// Selects every row in `0..event_count` in O(N) without sorting overhead, preserving the
    /// current active line (clamped to valid bounds, or `Some(0)` when non-empty).
    pub fn select_all_rows(&mut self) {
        let count = self
            .script
            .events_section()
            .map_or(0, ass_core::EventsSection::event_count);
        let active = (count > 0).then(|| self.active_line.map_or(0, |a| a.min(count - 1)));
        let all: Vec<usize> = (0..count).collect();
        self.set_selection_presorted(active, all);
    }

    /// Updates active line and selection set, flushing any pending amend on a different line.
    ///
    /// If flushing an orphaned amend buffer fails, the error is logged and stored for inspection
    /// via [`Self::take_last_flush_error`] rather than silently discarded.
    pub fn set_selection(&mut self, active: Option<usize>, selected: &[usize]) {
        if let Err(err) = self.flush_amend_for_selection(active) {
            eprintln!("document: set_selection failed to flush pending amend: {err}");
            self.update_cold_data(|data| data.last_flush_error = Some(err.to_string()));
        }
        self.apply_selection_state(active, selected);
    }

    /// Returns and clears the last error captured by [`Self::set_selection`], if any.
    #[must_use]
    pub fn take_last_flush_error(&mut self) -> Option<String> {
        self.cold_data_mut()?.last_flush_error.take()
    }

    fn cold_data_mut(&mut self) -> Option<&mut DocumentColdData> {
        self.cold.as_deref_mut()?.first_mut()
    }

    #[cold]
    fn update_cold_data(&mut self, update: impl FnOnce(&mut DocumentColdData)) {
        if let Some(data) = self.cold_data_mut() {
            update(data);
        } else {
            let mut data = DocumentColdData::default();
            update(&mut data);
            self.cold = Some(vec![data]);
        }
    }

    fn script_backings(&self) -> Option<&ScriptBackingHistory> {
        self.cold.as_deref()?.first()?.script_backings.as_deref()
    }

    fn script_backings_mut(&mut self) -> Option<&mut ScriptBackingHistory> {
        self.cold_data_mut()?.script_backings.as_deref_mut()
    }

    fn take_script_backings(&mut self) -> Option<Box<ScriptBackingHistory>> {
        self.cold_data_mut()?.script_backings.take()
    }

    fn set_script_backings(&mut self, history: Box<ScriptBackingHistory>) {
        self.update_cold_data(|data| data.script_backings = Some(history));
    }

    /// Whether the document has unsaved edits relative to the last save/open.
    #[inline]
    #[must_use]
    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    /// Whether the document has edits not yet captured by autosave.
    #[inline]
    #[must_use]
    pub fn is_autosave_dirty(&self) -> bool {
        if self.is_colour_pick_amend() {
            self.amend_prev_autosave_dirty.unwrap_or(false)
        } else {
            self.autosave_dirty
        }
    }

    /// Whether there are real unsaved edits to recover, not just a temporary color preview.
    #[inline]
    #[must_use]
    pub fn has_recoverable_unsaved_changes(&self) -> bool {
        if self.is_colour_pick_amend() {
            self.saved_undo_depth != Some(self.undo.undo_len())
        } else {
            self.is_dirty() || self.amended_text_line().is_some()
        }
    }

    /// Generation of the recoverable contents, excluding unaccepted color previews.
    /// Accepting the preview makes its edit generation eligible for the next snapshot.
    #[inline]
    #[must_use]
    pub fn autosave_commit_id(&self) -> u64 {
        if self.is_colour_pick_amend()
            && let Some(amend) = &self.amend_state
        {
            return amend.base_commit_id;
        }
        self.commit_id
    }

    /// Clears the autosave-dirty flag once an autosave snapshot has been written.
    #[inline]
    pub fn mark_autosaved(&mut self) {
        if self.is_colour_pick_amend() {
            // Acknowledging the pre-preview contents also protects them after Cancel.
            self.amend_prev_autosave_dirty = Some(false);
        }
        self.autosave_dirty = false;
    }

    /// Last observed file metadata stamp on disk, if saved or loaded from a backing file.
    #[inline]
    #[must_use]
    pub const fn disk_stamp(&self) -> Option<&DiskStamp> {
        self.last_disk_stamp.as_ref()
    }

    /// Current file path, if saved or loaded from disk.
    #[inline]
    #[must_use]
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Character encoding label (e.g. `"UTF-8"`).
    #[inline]
    #[must_use]
    pub fn encoding(&self) -> &str {
        &self.encoding
    }

    /// Original/most recently persisted file encoding detected or saved on disk.
    #[inline]
    #[must_use]
    pub fn detected_encoding(&self) -> &str {
        &self.detected_encoding
    }

    /// Updates encoding and BOM metadata synchronously on both the controller and underlying script.
    pub fn set_encoding_metadata(&mut self, encoding: &str, has_bom: bool) {
        encoding.clone_into(&mut self.encoding);
        encoding.clone_into(&mut self.detected_encoding);
        self.has_bom = has_bom;
        self.script.has_bom = has_bom;
    }

    /// Whether the file uses a UTF-8 BOM.
    #[inline]
    #[must_use]
    pub fn has_bom(&self) -> bool {
        self.has_bom
    }

    /// Process-global monotonically increasing unique identifier for this controller instance.
    #[inline]
    #[must_use]
    pub const fn instance_id(&self) -> u64 {
        self.instance_id
    }

    /// Monotonically increasing commit sequence number.
    #[inline]
    #[must_use]
    pub fn commit_id(&self) -> u64 {
        self.commit_id
    }

    /// Monotonically increasing revision counter incremented on every content change (`commit`,
    /// `amend_text`, `amend_time`, `undo`, `redo`, `reload_from_disk`); selection changes do not
    /// increment it.
    #[inline]
    #[must_use]
    pub const fn revision(&self) -> u64 {
        self.commit_id.wrapping_sub(self.commit_seed)
    }

    /// Monotonically increasing revision counter incremented on every structural, timing,
    /// metadata, undo/redo, or reload change, excluding in-place same-line `amend_text` edits.
    #[inline]
    #[must_use]
    #[allow(clippy::cast_lossless)]
    pub const fn non_text_revision(&self) -> u64 {
        self.non_text_revision as u64
    }

    /// Monotonically increasing revision counter incremented ONLY when `[Fonts]` / `[Graphics]`
    /// attachments change (or on `reload_from_disk`), allowing timing/text-only edits to skip
    /// cloning font attachment sections.
    #[inline]
    #[must_use]
    #[allow(clippy::cast_lossless)]
    pub const fn fonts_revision(&self) -> u64 {
        self.fonts_revision as u64
    }

    /// Clones the effective [`ScriptFile`] including any pending un-flushed [`Self::amend_text`]
    /// keystrokes WITHOUT calling [`Self::flush_amend`], so background autosave snapshots never
    /// fragment typing undo history.
    #[must_use]
    pub fn snapshot_script_with_pending_amend(&self) -> ScriptFile {
        self.clone_script_with_text_override(self.amended_text_line())
    }

    /// Text override for recovery snapshots, excluding the unaccepted Select Color preview.
    #[inline]
    #[must_use]
    pub fn recovery_amended_text_line(&self) -> Option<(usize, &str)> {
        if self.is_colour_pick_amend() {
            None
        } else {
            self.amended_text_line()
        }
    }

    /// Captures real unsaved edits without flushing anything or copying a color preview.
    #[must_use]
    pub fn snapshot_script_for_recovery(&self) -> ScriptFile {
        self.clone_script_with_text_override(self.recovery_amended_text_line())
    }

    fn clone_script_with_text_override(&self, amend: Option<(usize, &str)>) -> ScriptFile {
        let mut cloned = self.script.clone();
        if let Some((index, text)) = amend
            && let Some(ev) = cloned
                .events_section_mut()
                .and_then(|sec| sec.get_event_mut(index))
        {
            ass_core::history::set_event_text_preserving_extradata(ev, text);
        }
        cloned
    }

    /// Consumes the controller and returns the owned [`ScriptFile`] with any pending un-flushed
    /// [`Self::amend_text`] applied in place without cloning the script again.
    #[must_use]
    pub fn into_script(mut self) -> ScriptFile {
        if self.amend_text_idx != usize::MAX
            && let Some(ev) = self
                .script
                .events_section_mut()
                .and_then(|sec| sec.get_event_mut(self.amend_text_idx))
        {
            ass_core::history::set_event_text_preserving_extradata(ev, &self.amend_cur_text);
        }
        self.script
    }

    /// Description of the next undo step (including an active un-flushed amend).
    #[must_use]
    pub fn undo_description(&self) -> Option<&str> {
        if self.amend_state.is_some() {
            return Some(self.amend_desc.as_str());
        }
        if self.desc_cursor == 0 {
            return None;
        }
        self.descs
            .get(self.desc_cursor - 1)
            .map(|e| e.desc.as_str())
    }

    /// Description of the next redo step.
    #[must_use]
    pub fn redo_description(&self) -> Option<&str> {
        if self.amend_state.is_some() {
            return None;
        }
        self.descs.get(self.desc_cursor).map(|e| e.desc.as_str())
    }

    /// Updates the undo history byte cap while always preserving at least `min_steps` entries.
    pub fn set_undo_budget(&mut self, max_bytes: usize, min_steps: usize) {
        self.undo_min_steps = min_steps.max(1);
        let prev_len = self.undo.undo_len();
        self.undo.set_budget(max_bytes, min_steps);
        let new_len = self.undo.undo_len();
        let evicted = prev_len.saturating_sub(new_len);
        if evicted > 0 {
            self.advance_history_base(evicted);
            self.saved_undo_depth = self.saved_undo_depth.and_then(|d| d.checked_sub(evicted));
            for _ in 0..evicted.min(self.desc_cursor) {
                let _ = self.descs.pop_front();
                self.desc_cursor -= 1;
            }
        }
    }

    /// Approximate tracked memory usage of the undo + redo stacks in bytes.
    #[must_use]
    pub const fn undo_used_bytes(&self) -> usize {
        self.undo.used_bytes()
    }

    /// Configured undo memory cap in bytes.
    #[must_use]
    pub const fn undo_max_bytes(&self) -> usize {
        self.undo.max_bytes()
    }

    /// Configured minimum number of undo steps kept even when the memory cap is exceeded.
    #[must_use]
    pub const fn undo_min_steps(&self) -> usize {
        self.undo_min_steps
    }

    /// Persists Aegisub-compatible `_aegi_folddata` folds into `[Aegisub Extradata]` and event
    /// `{=<id>}` prefixes on the live script, marking the document modified and notifying listeners.
    ///
    /// # Errors
    /// Returns [`DocumentError`] if flushing a pending amend fails.
    pub fn try_sync_folds_to_script(
        &mut self,
        folds: &[ass_core::FoldRange],
    ) -> Result<(), DocumentError> {
        let existing = ass_core::extract_folds(&self.script);
        let unchanged = if existing.as_slice() == folds {
            true
        } else if existing.len() == folds.len() && folds.len() > 1 {
            let mut sorted = folds.to_vec();
            sorted.sort_by_key(|f| (f.start, std::cmp::Reverse(f.end), f.id));
            existing == sorted
        } else {
            false
        };
        if unchanged {
            return Ok(());
        }
        let mut sorted_after = folds.to_vec();
        sorted_after.sort_by_key(|f| (f.start, std::cmp::Reverse(f.end), f.id));
        let cmd = ass_core::extradata::sync_folds_command(&self.script, &sorted_after);
        let _ = self.commit("folds", cmd, CommitType::EXTRADATA)?;
        Ok(())
    }

    /// Persists Aegisub-compatible `_aegi_folddata` folds into `[Aegisub Extradata]` and event
    /// `{=<id>}` prefixes on the live script, marking the document modified.
    ///
    /// # Errors
    /// Returns [`DocumentError`] if flushing a pending amend fails.
    pub fn sync_folds_to_script(
        &mut self,
        folds: &[ass_core::FoldRange],
    ) -> Result<(), DocumentError> {
        self.try_sync_folds_to_script(folds)
    }

    /// Number of committed undo steps currently on the undo stack (excluding any un-flushed amend).
    #[inline]
    #[must_use]
    pub fn undo_len(&self) -> usize {
        self.undo.undo_len()
    }

    /// Whether an undo step is available.
    #[inline]
    #[must_use]
    pub fn can_undo(&self) -> bool {
        self.amend_state.is_some() || self.undo.undo_len() > 0
    }

    /// Whether a redo step is available.
    #[inline]
    #[must_use]
    pub fn can_redo(&self) -> bool {
        self.amend_state.is_none() && self.undo.redo_len() > 0
    }

    /// Whether the underlying undo stack holds any redo entries, regardless of an active
    /// un-flushed amend buffer (`Opus #9`).
    #[inline]
    #[must_use]
    pub fn has_redo_entries(&self) -> bool {
        self.undo.redo_len() > 0
    }

    /// Commits an [`EditCommand`] with a human-readable description and [`CommitType`] mask,
    /// flushing any open amend first and notifying listeners.
    ///
    /// # Errors
    /// Returns [`DocumentError::Ass`] if the command fails to apply.
    pub fn commit(
        &mut self,
        description: impl AsRef<str>,
        cmd: EditCommand,
        commit_type: CommitType,
    ) -> Result<u64, DocumentError> {
        self.settle_amend()?;
        if matches!(
            &cmd,
            EditCommand::Batch(cmds) if cmds.is_empty()
        ) || matches!(
            &cmd,
            EditCommand::ModifyEventTimes(changes) if changes.is_empty()
        ) || matches!(
            &cmd,
            EditCommand::InsertEvents(items) | EditCommand::DeleteEvents(items) if items.is_empty()
        ) {
            return Ok(self.commit_id);
        }
        self.undo.break_coalescing();
        let prev_len = self.undo.undo_len();
        self.undo.execute(&mut self.script, cmd)?;
        if self.saved_undo_depth.is_some_and(|d| d > prev_len) {
            self.saved_undo_depth = None;
        }
        let new_len = self.undo.undo_len();
        if self.desc_cursor < self.descs.len() {
            self.truncate_redo_descriptions();
        }
        self.descs.push_back(DescEntry {
            desc: UndoDescription::from_str_slice(description.as_ref()),
            commit_type,
        });
        self.desc_cursor = self.descs.len();
        if new_len <= prev_len {
            self.trim_after_eviction(prev_len, new_len);
            self.dirty = self.saved_undo_depth != Some(new_len);
        } else {
            self.dirty = true;
        }
        if commit_type.contains(CommitType::ORDER) {
            self.clamp_selection();
        }
        self.commit_id = self.commit_id.wrapping_add(1);
        self.non_text_revision = self.non_text_revision.wrapping_add(1);
        if commit_type.contains(CommitType::ATTACHMENTS) {
            self.fonts_revision = self.fonts_revision.wrapping_add(1);
        }
        self.autosave_dirty = true;
        self.notify(commit_type, false);
        Ok(self.commit_id)
    }

    /// Closes any open typing-coalescing burst on the undo stack (e.g. when a field loses focus).
    #[inline]
    pub fn break_coalescing(&mut self) {
        self.undo.break_coalescing();
    }

    /// Commits a coalescable [`EditCommand`] (such as continuous typing in `Actor` or `Effect`),
    /// merging consecutive edits that share `description` and target indices into a single undo
    /// step (`BUG-S2-3`).
    ///
    /// # Errors
    /// Returns [`DocumentError::Ass`] if the command fails to apply.
    pub fn commit_coalesced(
        &mut self,
        description: impl AsRef<str>,
        cmd: EditCommand,
        commit_type: CommitType,
    ) -> Result<u64, DocumentError> {
        self.settle_amend()?;
        if matches!(
            &cmd,
            EditCommand::Batch(cmds) if cmds.is_empty()
        ) || matches!(
            &cmd,
            EditCommand::ModifyEventTimes(changes) if changes.is_empty()
        ) || matches!(
            &cmd,
            EditCommand::InsertEvents(items) | EditCommand::DeleteEvents(items) if items.is_empty()
        ) {
            return Ok(self.commit_id);
        }
        let desc_str = description.as_ref();
        let same_desc = self.desc_cursor > 0
            && self
                .descs
                .get(self.desc_cursor - 1)
                .is_some_and(|e| e.desc == desc_str);
        // Never coalesce over the entry matching `saved_undo_depth` (or across a changed description):
        // mutating a saved undo entry in place destroys the clean save point and breaks `is_dirty()`.
        if !same_desc || self.saved_undo_depth == Some(self.undo.undo_len()) {
            self.undo.break_coalescing();
        }
        let prev_len = self.undo.undo_len();
        let coalesced = self.undo.execute_coalescable(&mut self.script, cmd)?;
        if self.saved_undo_depth.is_some_and(|d| d > prev_len) {
            self.saved_undo_depth = None;
        }
        let new_len = self.undo.undo_len();
        if coalesced {
            if new_len < prev_len {
                self.trim_after_eviction_exact(prev_len - new_len, new_len);
            }
            self.dirty = true;
        } else {
            if self.desc_cursor < self.descs.len() {
                self.truncate_redo_descriptions();
            }
            self.descs.push_back(DescEntry {
                desc: UndoDescription::from_str_slice(desc_str),
                commit_type,
            });
            self.desc_cursor = self.descs.len();
            if new_len <= prev_len {
                self.trim_after_eviction(prev_len, new_len);
                self.dirty = self.saved_undo_depth != Some(new_len);
            } else {
                self.dirty = true;
            }
        }
        if commit_type.contains(CommitType::ORDER) {
            self.clamp_selection();
        }
        self.commit_id = self.commit_id.wrapping_add(1);
        self.non_text_revision = self.non_text_revision.wrapping_add(1);
        if commit_type.contains(CommitType::ATTACHMENTS) {
            self.fonts_revision = self.fonts_revision.wrapping_add(1);
        }
        self.autosave_dirty = true;
        self.notify(commit_type, false);
        Ok(self.commit_id)
    }

    /// Amends the text of event `index` in place while typing.
    ///
    /// Consecutive calls targeting the same `index` and `description` perform **zero heap
    /// allocations** (assuming `new_text.len()` fits inside the pre-allocated 512-byte scratch
    /// capacity) and merge into a single undo entry upon [`Self::flush_amend`], [`Self::undo`],
    /// [`Self::commit`], or [`Self::save`].
    ///
    /// # Errors
    /// Returns [`DocumentError::InvalidEventIndex`] if `index` does not exist.
    #[inline]
    pub fn amend_text(
        &mut self,
        index: usize,
        description: &str,
        new_text: &str,
    ) -> Result<u64, DocumentError> {
        if self.amend_text_idx != index || self.amend_desc.as_str() != description {
            self.begin_amend_text(index, description)?;
        }
        self.amend_cur_text.clear();
        self.amend_cur_text.push_str(new_text);
        self.commit_id = self.commit_id.wrapping_add(1);
        self.dirty = true;
        self.autosave_dirty = true;
        self.notify(CommitType::TEXT, true);
        Ok(self.commit_id)
    }

    #[cold]
    #[inline(never)]
    fn begin_amend_text(&mut self, index: usize, description: &str) -> Result<(), DocumentError> {
        self.settle_amend()?;
        self.amend_prev_autosave_dirty = Some(self.autosave_dirty);
        let orig = self
            .script
            .events_section()
            .and_then(|s| s.get_event(index))
            .ok_or(DocumentError::InvalidEventIndex(index))?
            .text();
        self.amend_orig_text.clear();
        self.amend_orig_text.push_str(orig);
        self.amend_desc.clear();
        self.amend_desc.push_str(description);
        self.amend_text_idx = index;
        self.amend_state = Some(ActiveAmend {
            field: AmendField::Text(index),
            base_commit_id: self.commit_id,
            orig_time: AssTime::ZERO,
            cur_time: AssTime::ZERO,
            other_time: AssTime::ZERO,
        });
        Ok(())
    }

    /// Amends the start or end timestamp of event `index` in place with zero heap allocations.
    ///
    /// # Errors
    /// Returns [`DocumentError::InvalidEventIndex`] if `index` does not exist.
    pub fn amend_time(
        &mut self,
        index: usize,
        is_end: bool,
        description: &str,
        new_time: AssTime,
    ) -> Result<u64, DocumentError> {
        let target = if is_end {
            AmendField::EndTime(index)
        } else {
            AmendField::StartTime(index)
        };
        let same_target = matches!(self.amend_state, Some(ref a) if a.field == target)
            && self.amend_desc == description;
        if same_target {
            if let Some(ref mut a) = self.amend_state {
                a.cur_time = new_time;
            }
            if let Some(ev) = self
                .script
                .events_section_mut()
                .and_then(|s| s.get_event_mut(index))
            {
                if is_end {
                    ev.set_end(new_time);
                } else {
                    ev.set_start(new_time);
                }
            }
        } else {
            self.settle_amend()?;
            self.amend_prev_autosave_dirty = Some(self.autosave_dirty);
            let ev = self
                .script
                .events_section_mut()
                .and_then(|s| s.get_event_mut(index))
                .ok_or(DocumentError::InvalidEventIndex(index))?;
            let (orig_time, other_time) = if is_end {
                let orig = ev.end();
                let other = ev.start();
                ev.set_end(new_time);
                (orig, other)
            } else {
                let orig = ev.start();
                let other = ev.end();
                ev.set_start(new_time);
                (orig, other)
            };
            self.amend_desc.clear();
            self.amend_desc.push_str(description);
            self.amend_text_idx = usize::MAX;
            self.amend_state = Some(ActiveAmend {
                field: target,
                base_commit_id: self.commit_id,
                orig_time,
                cur_time: new_time,
                other_time,
            });
        }
        self.commit_id = self.commit_id.wrapping_add(1);
        self.non_text_revision = self.non_text_revision.wrapping_add(1);
        self.dirty = true;
        self.autosave_dirty = true;
        self.notify(CommitType::TIMES, true);
        Ok(self.commit_id)
    }

    /// Flushes any active amend buffer into the [`UndoHistory`] as a single reversible command.
    ///
    /// An unaccepted `Select Color` live preview is not a document edit, so it is left untouched
    /// (see [`Self::commit_colour_preview`] and [`Self::discard_amend`]).
    ///
    /// # Errors
    /// Returns [`DocumentError::Ass`] if applying the flushed command fails.
    #[inline]
    pub fn flush_amend(&mut self) -> Result<(), DocumentError> {
        if self.amend_state.is_none() || self.is_colour_pick_amend() {
            return Ok(());
        }
        self.flush_amend_slow()
    }

    /// Commits an accepted `Select Color` preview as one undo step (also flushes any other amend).
    ///
    /// # Errors
    /// Returns [`DocumentError::Ass`] if applying the flushed command fails.
    pub fn commit_colour_preview(&mut self) -> Result<(), DocumentError> {
        self.flush_amend_slow()
    }

    /// Clears the amend buffer before another change: real edits are flushed into the history, an
    /// unaccepted `Select Color` preview is discarded.
    #[inline]
    fn settle_amend(&mut self) -> Result<(), DocumentError> {
        if self.is_colour_pick_amend() {
            let _ = self.discard_amend();
            return Ok(());
        }
        self.flush_amend()
    }

    /// Atomically discards any active uncommitted amend buffer without pushing an undo entry,
    /// restoring pre-amend text/timing and dirty flags.
    ///
    /// Returns `Some(line_idx)` if an amend was active and discarded, or `None` otherwise.
    pub fn discard_amend(&mut self) -> Option<usize> {
        let active = self.amend_state.take()?;
        self.amend_text_idx = usize::MAX;
        self.amend_desc.clear();
        let (line_idx, commit_type) = match active.field {
            AmendField::Text(index) => {
                self.amend_cur_text.clear();
                self.amend_orig_text.clear();
                (index, CommitType::TEXT)
            }
            AmendField::StartTime(index) => {
                if let Some(ev) = self
                    .script
                    .events_section_mut()
                    .and_then(|s| s.get_event_mut(index))
                {
                    ev.set_start(active.orig_time);
                }
                self.non_text_revision = self.non_text_revision.wrapping_add(1);
                (index, CommitType::TIMES)
            }
            AmendField::EndTime(index) => {
                if let Some(ev) = self
                    .script
                    .events_section_mut()
                    .and_then(|s| s.get_event_mut(index))
                {
                    ev.set_end(active.orig_time);
                }
                self.non_text_revision = self.non_text_revision.wrapping_add(1);
                (index, CommitType::TIMES)
            }
        };
        self.commit_id = self.commit_id.wrapping_add(1);
        self.dirty = self.saved_undo_depth != Some(self.undo.undo_len());
        if let Some(prev) = self.amend_prev_autosave_dirty.take() {
            self.autosave_dirty = prev;
        }
        self.notify(commit_type, false);
        Some(line_idx)
    }

    #[cold]
    #[inline(never)]
    fn trim_after_eviction_exact(&mut self, evicted: usize, new_len: usize) {
        if evicted > 0 {
            self.advance_history_base(evicted);
            self.saved_undo_depth = self.saved_undo_depth.and_then(|d| d.checked_sub(evicted));
        }
        let excess = self.desc_cursor.saturating_sub(new_len);
        for _ in 0..excess {
            let _ = self.descs.pop_front();
            self.desc_cursor -= 1;
        }
    }

    #[cold]
    #[inline(never)]
    fn trim_after_eviction(&mut self, prev_len: usize, new_len: usize) {
        self.trim_after_eviction_exact((prev_len + 1).saturating_sub(new_len), new_len);
    }

    #[inline(never)]
    fn flush_amend_slow(&mut self) -> Result<(), DocumentError> {
        self.amend_text_idx = usize::MAX;
        let Some(active) = self.amend_state.take() else {
            return Ok(());
        };
        let (cmd, commit_type) = match active.field {
            AmendField::Text(index) => {
                if self.amend_orig_text == self.amend_cur_text {
                    self.dirty = self.saved_undo_depth != Some(self.undo.undo_len());
                    self.autosave_dirty = self.dirty;
                    return Ok(());
                }
                (
                    EditCommand::ModifyEventText {
                        index,
                        before: self.amend_orig_text.clone(),
                        after: self.amend_cur_text.clone(),
                    },
                    CommitType::TEXT,
                )
            }
            AmendField::StartTime(index) | AmendField::EndTime(index) => {
                if active.orig_time == active.cur_time {
                    self.dirty = self.saved_undo_depth != Some(self.undo.undo_len());
                    self.autosave_dirty = self.dirty;
                    return Ok(());
                }
                let (before_start, before_end, after_start, after_end) = match active.field {
                    AmendField::StartTime(_) => (
                        active.orig_time,
                        active.other_time,
                        active.cur_time,
                        active.other_time,
                    ),
                    AmendField::EndTime(_) => (
                        active.other_time,
                        active.orig_time,
                        active.other_time,
                        active.cur_time,
                    ),
                    AmendField::Text(_) => unreachable!(),
                };
                (
                    EditCommand::ModifyEventTime(EventTimeChange {
                        index,
                        before_start,
                        before_end,
                        after_start,
                        after_end,
                    }),
                    CommitType::TIMES,
                )
            }
        };
        self.undo.break_coalescing();
        let prev_len = self.undo.undo_len();
        let saved_before = self.saved_undo_depth;
        if self.saved_undo_depth.is_some_and(|d| d > prev_len) {
            self.saved_undo_depth = None;
        }
        if let Err(err) = self.undo.execute(&mut self.script, cmd) {
            self.saved_undo_depth = saved_before;
            if let AmendField::Text(index) = active.field {
                self.amend_text_idx = index;
            }
            self.amend_state = Some(active);
            return Err(err.into());
        }
        let new_len = self.undo.undo_len();
        if self.desc_cursor < self.descs.len() {
            self.truncate_redo_descriptions();
        }
        self.descs.push_back(DescEntry {
            desc: UndoDescription::from_str_slice(&self.amend_desc),
            commit_type,
        });
        self.desc_cursor = self.descs.len();
        if new_len <= prev_len {
            self.trim_after_eviction(prev_len, new_len);
        }
        self.non_text_revision = self.non_text_revision.wrapping_add(1);
        self.dirty = self.saved_undo_depth != Some(new_len);
        self.autosave_dirty = self.dirty;
        Ok(())
    }

    /// Replaces all subtitle content as one undoable operation while starting an unsaved file
    /// identity. Some non-ASS opens carry a host path without a backing ASS document path; capture
    /// the two independently so undo restores the path that the editor actually used.
    ///
    /// Import-aware hosts must step history with [`Self::undo_with_backing_change`] and
    /// [`Self::redo_with_backing_change`] so script-swap steps restore the inactive backing and
    /// document identity instead of leaving them unswapped.
    ///
    /// # Errors
    /// Returns a document error if settling a previous edit fails or the two histories disagree.
    pub fn replace_script_as_import(
        &mut self,
        incoming: ScriptFile,
        description: &str,
        old_name: &str,
        old_host_path: Option<&Path>,
        import_name: String,
    ) -> Result<(), DocumentError> {
        self.settle_amend()?;
        let previous_len = self.undo.undo_len();
        if self.desc_cursor != previous_len
            || self.descs.len() != previous_len.saturating_add(self.undo.redo_len())
        {
            return Err(DocumentError::MissingImportedScriptBacking);
        }
        if self
            .saved_undo_depth
            .is_some_and(|depth| depth > previous_len)
        {
            self.saved_undo_depth = None;
        }
        let has_bom = incoming.has_bom;
        let active_line = incoming.events().next().map(|_| 0);
        let mut history = self.take_script_backings().unwrap_or_default();
        history.active_identity = Some(ScriptHistoryIdentity {
            display_name: old_name.to_owned(),
            host_path: old_host_path.map(Path::to_path_buf),
            document_path_at_capture: self.path.clone(),
        });
        let bytes = ass_core::history::script_storage_bytes(&self.script)
            .max(ass_core::history::script_storage_bytes(&incoming));
        self.undo.push_accounted_noop(bytes);
        let mut inactive = ScriptSwapBacking {
            script: Box::new(incoming),
            accounted_script_bytes: bytes,
            identity: Some(ScriptHistoryIdentity {
                display_name: import_name,
                host_path: None,
                document_path_at_capture: None,
            }),
            path: None,
            encoding: "UTF-8".to_owned(),
            detected_encoding: "UTF-8".to_owned(),
            has_bom,
            disk_stamp: None,
            saved_undo_position: None,
            load_warnings: Vec::new(),
            active_line,
            selection: active_line.into_iter().collect(),
        };
        self.swap_script_backing(&mut history.active_identity, history.base, &mut inactive);
        self.descs.truncate(self.desc_cursor);
        history.truncate_redo(self.desc_cursor);
        history
            .entries
            .insert(history.base + self.desc_cursor, inactive);
        self.set_script_backings(history);
        self.descs.push_back(DescEntry {
            desc: UndoDescription::from_str_slice(description),
            commit_type: CommitType::EVERYTHING.union(CommitType::SCRIPT_SWAP),
        });
        self.desc_cursor = self.descs.len();
        let new_len = self.undo.undo_len();
        if new_len <= previous_len {
            self.trim_after_eviction(previous_len, new_len);
        }
        self.dirty = true;
        self.autosave_dirty = true;
        self.commit_id = self.commit_id.wrapping_add(1);
        self.non_text_revision = self.non_text_revision.wrapping_add(1);
        self.fonts_revision = self.fonts_revision.wrapping_add(1);
        self.notify(CommitType::EVERYTHING, false);
        Ok(())
    }

    /// File identity of the current side of a script import; after Save As use its actual new path.
    #[must_use]
    pub fn imported_script_identity(&self) -> Option<(&str, Option<&Path>)> {
        let identity = self.script_backings()?.active_identity.as_ref()?;
        let path = self.path();
        if path == identity.document_path_at_capture.as_deref() {
            return Some((&identity.display_name, identity.host_path.as_deref()));
        }
        let title = path
            .and_then(Path::file_name)
            .and_then(std::ffi::OsStr::to_str)
            .unwrap_or(&identity.display_name);
        Some((title, path))
    }

    fn swap_script_backing(
        &mut self,
        active_identity: &mut Option<ScriptHistoryIdentity>,
        history_base: usize,
        inactive: &mut ScriptSwapBacking,
    ) {
        let departing_position = self.saved_undo_depth.map(|d| history_base + d);
        self.saved_undo_depth = inactive
            .saved_undo_position
            .and_then(|pos| pos.checked_sub(history_base));
        inactive.saved_undo_position = departing_position;
        // Never revive a previous instance ID while a stale async result can still refer to it.
        self.instance_id = NEXT_DOC_INSTANCE_ID.fetch_add(1, Ordering::Relaxed);
        self.selection_revision = self.selection_revision.wrapping_add(1);
        std::mem::swap(&mut self.script, inactive.script.as_mut());
        std::mem::swap(active_identity, &mut inactive.identity);
        std::mem::swap(&mut self.path, &mut inactive.path);
        std::mem::swap(&mut self.encoding, &mut inactive.encoding);
        std::mem::swap(&mut self.detected_encoding, &mut inactive.detected_encoding);
        std::mem::swap(&mut self.has_bom, &mut inactive.has_bom);
        std::mem::swap(&mut self.last_disk_stamp, &mut inactive.disk_stamp);
        std::mem::swap(&mut self.last_load_warnings, &mut inactive.load_warnings);
        std::mem::swap(&mut self.active_line, &mut inactive.active_line);
        std::mem::swap(&mut self.selection, &mut inactive.selection);
    }

    #[cold]
    #[inline(never)]
    fn advance_history_base(&mut self, evicted: usize) {
        if let Some(history) = self.script_backings_mut() {
            history.base += evicted;
            while history
                .entries
                .first_key_value()
                .is_some_and(|(&key, _)| key < history.base)
            {
                history.entries.pop_first();
            }
        }
    }

    #[cold]
    #[inline(never)]
    fn truncate_redo_descriptions(&mut self) {
        let cursor = self.desc_cursor;
        self.descs.truncate(cursor);
        if let Some(history) = self.script_backings_mut() {
            history.truncate_redo(cursor);
        }
    }

    #[cold]
    #[inline(never)]
    fn finish_import_history_step(
        &mut self,
        index: usize,
        redo: bool,
    ) -> Result<Option<(UndoDescription, bool)>, DocumentError> {
        let marker = CommitType::EVERYTHING.union(CommitType::SCRIPT_SWAP);
        if self.desc_cursor.checked_sub(usize::from(!redo)) != Some(index)
            || self
                .descs
                .get(index)
                .is_none_or(|entry| entry.commit_type != marker)
        {
            return Err(DocumentError::MissingImportedScriptBacking);
        }
        let Some(mut history) = self.take_script_backings() else {
            return Err(DocumentError::MissingImportedScriptBacking);
        };
        let Some(inactive) = history
            .base
            .checked_add(index)
            .and_then(|key| history.entries.get_mut(&key))
        else {
            self.set_script_backings(history);
            return Err(DocumentError::MissingImportedScriptBacking);
        };
        if !self
            .undo
            .step_accounted_noop(self.desc_cursor, redo, inactive.accounted_script_bytes)
        {
            // No cursor or script has moved on a mismatch.
            self.set_script_backings(history);
            return Err(DocumentError::MissingImportedScriptBacking);
        }

        self.desc_cursor = index + usize::from(redo);
        let desc = self.descs[index].desc.clone();
        self.swap_script_backing(&mut history.active_identity, history.base, inactive);
        self.set_script_backings(history);
        self.clamp_selection();
        self.commit_id = self.commit_id.wrapping_add(1);
        self.non_text_revision = self.non_text_revision.wrapping_add(1);
        self.fonts_revision = self.fonts_revision.wrapping_add(1);
        self.dirty = self.saved_undo_depth != Some(self.undo.undo_len());
        self.autosave_dirty = self.dirty;
        // A complete replacement always has the public EVERYTHING flags, not the private tag.
        self.notify(CommitType::EVERYTHING, false);
        Ok(Some((desc, true)))
    }

    fn entry_is_script_swap(&self, index: usize) -> bool {
        self.descs
            .get(index)
            .is_some_and(|entry| entry.commit_type.contains(CommitType::SCRIPT_SWAP))
    }

    /// Undoes the most recent edit (flushing any active amend first) and returns its description.
    ///
    /// # Errors
    /// Returns [`DocumentError::Ass`] if reverting fails.
    pub fn undo(&mut self) -> Result<Option<UndoDescription>, DocumentError> {
        self.settle_amend()?;
        if !self.undo.undo(&mut self.script)? {
            return Ok(None);
        }
        let (desc, commit_type) = if self.desc_cursor > 0 {
            self.desc_cursor -= 1;
            let e = &self.descs[self.desc_cursor];
            (e.desc.clone(), e.commit_type)
        } else {
            (UndoDescription::EMPTY, CommitType::EVERYTHING)
        };
        if commit_type.contains(CommitType::ORDER) {
            self.clamp_selection();
        }
        self.commit_id = self.commit_id.wrapping_add(1);
        self.non_text_revision = self.non_text_revision.wrapping_add(1);
        if commit_type.contains(CommitType::ATTACHMENTS) {
            self.fonts_revision = self.fonts_revision.wrapping_add(1);
        }
        self.dirty = self.saved_undo_depth != Some(self.undo.undo_len());
        self.autosave_dirty = self.dirty;
        self.notify(commit_type, false);
        Ok(Some(desc))
    }

    /// Redoes the most recently undone edit and returns its description.
    ///
    /// # Errors
    /// Returns [`DocumentError::Ass`] if re-applying fails.
    pub fn redo(&mut self) -> Result<Option<UndoDescription>, DocumentError> {
        self.settle_amend()?;
        if !self.undo.redo(&mut self.script)? {
            return Ok(None);
        }
        let (desc, commit_type) = if self.desc_cursor < self.descs.len() {
            let e = &self.descs[self.desc_cursor];
            self.desc_cursor += 1;
            (e.desc.clone(), e.commit_type)
        } else {
            (UndoDescription::EMPTY, CommitType::EVERYTHING)
        };
        if commit_type.contains(CommitType::ORDER) {
            self.clamp_selection();
        }
        self.commit_id = self.commit_id.wrapping_add(1);
        self.non_text_revision = self.non_text_revision.wrapping_add(1);
        if commit_type.contains(CommitType::ATTACHMENTS) {
            self.fonts_revision = self.fonts_revision.wrapping_add(1);
        }
        self.dirty = self.saved_undo_depth != Some(self.undo.undo_len());
        self.autosave_dirty = self.dirty;
        self.notify(commit_type, false);
        Ok(Some(desc))
    }

    /// Host hook for restoring the backing identity of an undoable import.
    ///
    /// # Errors
    /// Returns the same error as [`Self::undo`], or
    /// [`DocumentError::MissingImportedScriptBacking`] if an import step cannot be restored.
    pub fn undo_with_backing_change(
        &mut self,
    ) -> Result<Option<(UndoDescription, bool)>, DocumentError> {
        if self.cold.is_some() {
            self.settle_amend()?;
            let swap_index = self.desc_cursor.checked_sub(1);
            if let Some(index) = swap_index.filter(|&i| self.entry_is_script_swap(i)) {
                return self.finish_import_history_step(index, false);
            }
        }
        Ok(self.undo()?.map(|desc| (desc, false)))
    }

    /// Host hook for restoring the backing identity of an undoable import.
    ///
    /// # Errors
    /// Returns the same error as [`Self::redo`], or
    /// [`DocumentError::MissingImportedScriptBacking`] if an import step cannot be restored.
    pub fn redo_with_backing_change(
        &mut self,
    ) -> Result<Option<(UndoDescription, bool)>, DocumentError> {
        if self.cold.is_some() {
            self.settle_amend()?;
            let index = self.desc_cursor;
            if self.entry_is_script_swap(index) {
                return self.finish_import_history_step(index, true);
            }
        }
        Ok(self.redo()?.map(|desc| (desc, false)))
    }

    /// Saves the document to its current path using [`autosave::write_atomic`].
    ///
    /// # Errors
    /// Returns [`DocumentError::NoPath`] if no path is set, or [`DocumentError::Autosave`].
    pub fn save(&mut self) -> Result<(), DocumentError> {
        let Some(path) = self.path.clone() else {
            return Err(DocumentError::NoPath);
        };
        self.save_as(&path)
    }

    /// Saves the document to `dest` via [`autosave::write_atomic_fast`] and updates path, encoding,
    /// dirty flags, and post-rename [`DiskStamp`].
    ///
    /// # Errors
    /// Returns [`DocumentError::Autosave`] or [`DocumentError::Ass`].
    pub fn save_as(&mut self, dest: &Path) -> Result<(), DocumentError> {
        self.save_as_with_durability(dest, false)
    }

    /// Saves the document to `dest` with configurable `durability_sync` (`FlushFileBuffers` /
    /// `sync_all` when `true`) and updates path, encoding, dirty flags, and post-rename
    /// [`DiskStamp`].
    ///
    /// # Errors
    /// Returns [`DocumentError::Autosave`] or [`DocumentError::Ass`].
    pub fn save_as_with_durability(
        &mut self,
        dest: &Path,
        durability_sync: bool,
    ) -> Result<(), DocumentError> {
        self.settle_amend()?;
        self.undo.break_coalescing();
        let bytes = serialize_ass_bytes(&self.script);
        let meta = if durability_sync {
            write_atomic_with_durability(dest, &bytes, true)?
        } else {
            write_atomic_fast(dest, &bytes)?
        };
        self.path = Some(dest.to_path_buf());
        "UTF-8".clone_into(&mut self.encoding);
        "UTF-8".clone_into(&mut self.detected_encoding);
        self.has_bom = self.script.has_bom;
        self.saved_undo_depth = Some(self.undo.undo_len());
        self.dirty = false;
        self.autosave_dirty = false;
        self.last_disk_stamp = Some(DiskStamp::from_bytes(&meta, bytes));
        Ok(())
    }

    /// Verifies non-destructively (without touching disk or clearing dirty flags) whether `text`
    /// can be represented losslessly in `encoding`.
    ///
    /// # Errors
    /// Returns [`DocumentError::SubtitleFormat`] if `encoding` is unrecognized or any character
    /// cannot be encoded cleanly.
    pub fn check_text_encoding_lossless(text: &str, encoding: &str) -> Result<(), DocumentError> {
        let stripped = text.strip_prefix('\u{FEFF}').unwrap_or(text);
        fmt_check_text_encoding_lossless(stripped, encoding)?;
        Ok(())
    }

    /// Non-destructive pre-save representability check for the effective document text (including
    /// any pending un-flushed amend keystrokes) against `target_encoding` (defaults to current
    /// `self.encoding()`). Never touches disk and never mutates `dirty` or undo history.
    ///
    /// # Errors
    /// Returns [`DocumentError::SubtitleFormat`] (`UnmappableCharacters` / `InvalidEncoding`) when
    /// saving in that charset would drop or corrupt characters.
    pub fn check_save_encoding_lossless(
        &self,
        target_encoding: Option<&str>,
    ) -> Result<(), DocumentError> {
        let enc = target_encoding.unwrap_or(&self.encoding);
        let text = if self.amend_text_idx == usize::MAX {
            serialize_ass(&self.script)
        } else {
            serialize_ass(&self.snapshot_script_with_pending_amend())
        };
        Self::check_text_encoding_lossless(&text, enc)
    }

    /// Encodes the effective document strictly in `encoding` (respecting `has_bom`), failing
    /// before touching disk if any character is unrepresentable.
    ///
    /// # Errors
    /// Returns [`DocumentError::SubtitleFormat`] on invalid encoding or unmappable characters.
    pub fn encode_script_strict(
        &self,
        encoding: &str,
        has_bom: bool,
    ) -> Result<Vec<u8>, DocumentError> {
        let text = if self.amend_text_idx == usize::MAX {
            serialize_ass(&self.script)
        } else {
            serialize_ass(&self.snapshot_script_with_pending_amend())
        };
        let stripped = text.strip_prefix('\u{FEFF}').unwrap_or(&text);
        Ok(fmt_encode_text_strict(stripped, encoding, has_bom)?)
    }

    /// Atomically saves the document under `encoding` and `has_bom` ONLY if every character is
    /// strictly representable without lossy substitution; otherwise leaves `dest` untouched and
    /// preserves `dirty`.
    ///
    /// # Errors
    /// Returns [`DocumentError::SubtitleFormat`] if encoding fails, or [`DocumentError::Autosave`]
    /// / [`DocumentError::Ass`] on write failures.
    pub fn save_as_strict(
        &mut self,
        dest: &Path,
        encoding: &str,
        has_bom: bool,
        durability_sync: bool,
    ) -> Result<(), DocumentError> {
        self.save_as_strict_with_publication(
            dest,
            encoding,
            has_bom,
            durability_sync,
            AtomicPublication::Replace,
        )
    }

    /// Strict Save As with the destination publication policy selected by the caller.
    pub fn save_as_strict_with_publication(
        &mut self,
        dest: &Path,
        encoding: &str,
        has_bom: bool,
        durability_sync: bool,
        publication: AtomicPublication,
    ) -> Result<(), DocumentError> {
        let bytes = self.encode_script_strict(encoding, has_bom)?;
        self.save_encoded_bytes_with_publication(
            dest,
            bytes,
            encoding,
            has_bom,
            durability_sync,
            publication,
        )
    }

    /// Associates an already-decoded script with its backing file.
    pub fn associate_open_file(&mut self, path: &Path, stamp: DiskStamp) {
        self.last_disk_stamp = Some(stamp);
        self.path = Some(path.to_path_buf());
    }

    /// Associates an already-decoded script with its backing file plus original charset metadata
    /// (`encoding`, `has_bom`, and parse/decode warnings) so GUI open paths retain full fidelity.
    pub fn associate_open_file_with_metadata(
        &mut self,
        path: &Path,
        stamp: DiskStamp,
        encoding: &str,
        has_bom: bool,
        warnings: Vec<ParseWarning>,
    ) {
        self.last_disk_stamp = Some(stamp);
        self.path = Some(path.to_path_buf());
        encoding.clone_into(&mut self.encoding);
        encoding.clone_into(&mut self.detected_encoding);
        self.has_bom = has_bom;
        self.script.has_bom = has_bom;
        self.last_load_warnings = warnings;
    }

    /// Saves pre-encoded `bytes` (e.g. preserved `Shift_JIS` / GBK / UTF-16LE bytes) atomically to
    /// `dest` while updating path, encoding, BOM flag, dirty state, and post-rename [`DiskStamp`].
    ///
    /// # Errors
    /// Returns [`DocumentError::Autosave`] or [`DocumentError::Ass`].
    pub fn save_encoded_bytes_with_durability<'a>(
        &mut self,
        dest: &Path,
        bytes: impl Into<Cow<'a, [u8]>>,
        encoding: &str,
        has_bom: bool,
        durability_sync: bool,
    ) -> Result<(), DocumentError> {
        self.save_encoded_bytes_with_publication(
            dest,
            bytes,
            encoding,
            has_bom,
            durability_sync,
            AtomicPublication::Replace,
        )
    }

    /// Saves the encoded document and updates its identity only after successful publication.
    pub fn save_encoded_bytes_with_publication<'a>(
        &mut self,
        dest: &Path,
        bytes: impl Into<Cow<'a, [u8]>>,
        encoding: &str,
        has_bom: bool,
        durability_sync: bool,
        publication: AtomicPublication,
    ) -> Result<(), DocumentError> {
        self.settle_amend()?;
        self.undo.break_coalescing();
        let bytes = bytes.into();
        let meta =
            write_atomic_metadata_with_publication(dest, &bytes, durability_sync, publication)?;
        self.path = Some(dest.to_path_buf());
        encoding.clone_into(&mut self.encoding);
        encoding.clone_into(&mut self.detected_encoding);
        self.has_bom = has_bom;
        self.script.has_bom = has_bom;
        self.saved_undo_depth = Some(self.undo.undo_len());
        self.dirty = false;
        self.autosave_dirty = false;
        self.last_disk_stamp = Some(DiskStamp::from_bytes(&meta, bytes));
        Ok(())
    }

    /// Records the project metadata that was actually written when moving the save directory.
    /// The validated section index comes from the save patch prepared against this document.
    /// Relative media paths in this metadata now belong to the new backing file, independently
    /// of the undo/redo history for subtitle edits. No text, timing or selection is changed.
    pub fn record_saved_project_garbage(
        &mut self,
        index: usize,
        section: Option<KeyValueSection>,
        invalidate_line_endings: bool,
    ) {
        let sections = &mut self.script.sections;
        let present = matches!(sections.get(index), Some(Section::AegisubGarbage(_)));
        let topology_changed = match (present, section) {
            (true, Some(next)) => {
                sections[index] = Section::AegisubGarbage(next);
                false
            }
            (true, None) => {
                sections.remove(index);
                true
            }
            (false, Some(new)) if index <= sections.len() => {
                sections.insert(index, Section::AegisubGarbage(new));
                true
            }
            _ => false,
        };
        if topology_changed || invalidate_line_endings {
            self.script.line_endings = None;
        }
    }

    /// Marks an open script as saved to `dest` under `encoding`, clearing dirty flags (`I-06`).
    pub fn mark_saved_at(&mut self, dest: &Path, encoding: &str, stamp: Option<DiskStamp>) {
        self.mark_saved_at_with_bom(dest, encoding, self.script.has_bom, stamp);
    }

    /// Marks an open script as saved to `dest` under `encoding` and explicit `has_bom`, updating
    /// `detected_encoding` and `has_bom` metadata consistently across `.ass`/`.ssa`/format saves.
    pub fn mark_saved_at_with_bom(
        &mut self,
        dest: &Path,
        encoding: &str,
        has_bom: bool,
        stamp: Option<DiskStamp>,
    ) {
        self.undo.break_coalescing();
        self.path = Some(dest.to_path_buf());
        encoding.clone_into(&mut self.encoding);
        encoding.clone_into(&mut self.detected_encoding);
        self.has_bom = has_bom;
        self.script.has_bom = has_bom;
        self.saved_undo_depth = Some(self.undo.undo_len());
        self.dirty = false;
        self.autosave_dirty = false;
        self.last_disk_stamp = stamp;
    }

    /// Marks a crash-recovered document as dirty with no saved backing file so `Save` prompts
    /// instead of overwriting the temporary autosave snapshot (`D-04`).
    pub fn mark_recovered_dirty(&mut self) {
        if self.commit_id == 0 || self.commit_id != self.commit_seed {
            let next = NEXT_COMMIT_SEED.fetch_add(1 << 20, Ordering::Relaxed);
            self.commit_id = next;
            self.commit_seed = next;
        }
        self.path = None;
        self.last_disk_stamp = None;
        self.saved_undo_depth = None;
        self.dirty = true;
        self.autosave_dirty = true;
    }

    /// Returns true if the backing file changed or its current contents cannot be verified.
    #[must_use]
    pub fn needs_reload_from_disk(&self) -> bool {
        let (Some(path), Some(stamp)) = (&self.path, &self.last_disk_stamp) else {
            return false;
        };
        !matches!(stamp.matches_path(path), Ok(true))
    }

    /// Reloads the script from its current path on disk, resetting undo/redo and dirty state.
    ///
    /// # Errors
    /// Returns [`DocumentError::NoPath`] or [`DocumentError::Io`].
    pub fn reload_from_disk(&mut self) -> Result<(), DocumentError> {
        let Some(path) = self.path.clone() else {
            return Err(DocumentError::NoPath);
        };
        let (bytes, stamp) = DiskStamp::read(&path)?;
        let (outcome, enc) = ass_core::parse_ass_bytes(&bytes);
        enc.name.clone_into(&mut self.encoding);
        enc.name.clone_into(&mut self.detected_encoding);
        self.has_bom = enc.has_bom;
        self.script = outcome.value;
        self.script.has_bom = enc.has_bom;
        self.last_load_warnings = outcome.warnings;
        let max_bytes = self.undo.max_bytes();
        self.undo = UndoHistory::with_budget(max_bytes, self.undo_min_steps);
        self.descs.clear();
        self.desc_cursor = 0;
        self.cold = None;
        self.amend_text_idx = usize::MAX;
        self.amend_state = None;
        let count = self
            .script
            .events_section()
            .map_or(0, ass_core::EventsSection::event_count);
        self.active_line = if count > 0 { Some(0) } else { None };
        self.selection = if count > 0 { vec![0] } else { Vec::new() };
        self.commit_id = self.commit_id.wrapping_add(1);
        self.non_text_revision = self.non_text_revision.wrapping_add(1);
        self.fonts_revision = self.fonts_revision.wrapping_add(1);
        self.saved_undo_depth = Some(0);
        self.dirty = false;
        self.autosave_dirty = false;
        self.last_disk_stamp = Some(stamp);
        self.notify(CommitType::EVERYTHING, false);
        Ok(())
    }

    #[inline]
    fn notify(&mut self, commit_type: CommitType, is_amend: bool) {
        if self.listeners.is_empty() {
            return;
        }
        let ev = ChangeNotification {
            commit_type,
            commit_id: self.commit_id,
            active_line: self.active_line,
            is_amend,
        };
        for l in &mut self.listeners {
            l.on_document_changed(ev);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ass_core::AssEvent;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountListener {
        calls: Arc<AtomicUsize>,
        last_type: Arc<std::sync::Mutex<CommitType>>,
    }

    impl DocumentListener for CountListener {
        fn on_document_changed(&mut self, event: ChangeNotification) {
            self.calls.fetch_add(1, Ordering::Relaxed);
            *self.last_type.lock().expect("lock") = event.commit_type;
        }
    }

    #[test]
    fn commit_amend_undo_redo_save_and_disk_reload() {
        let mut script = ScriptFile::new_default();
        script.ensure_events_section_mut().insert_event(
            0,
            AssEvent::dialogue(AssTime::ZERO, AssTime::from_cs(200), "Hello"),
        );
        let mut doc = DocumentController::new(script);

        let calls = Arc::new(AtomicUsize::new(0));
        let last_type = Arc::new(std::sync::Mutex::new(CommitType::NONE));
        doc.add_listener(Box::new(CountListener {
            calls: Arc::clone(&calls),
            last_type: Arc::clone(&last_type),
        }));

        // Consecutive amends merge into one undo step
        doc.amend_text(0, "typing", "Hello w").expect("amend 1");
        doc.amend_text(0, "typing", "Hello world").expect("amend 2");
        assert_eq!(doc.effective_event_text(0), Some("Hello world"));
        assert!(doc.is_dirty());
        assert!(doc.is_autosave_dirty());
        assert_eq!(doc.undo_description(), Some("typing"));

        // Undo reverts the entire merged typing session
        let undone = doc.undo().expect("undo");
        assert_eq!(undone.as_deref(), Some("typing"));
        assert_eq!(doc.effective_event_text(0), Some("Hello"));

        // Redo restores it
        let redone = doc.redo().expect("redo");
        assert_eq!(redone.as_deref(), Some("typing"));
        assert_eq!(doc.effective_event_text(0), Some("Hello world"));

        // Atomic save + external modification detection + reload
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("test.ass");
        doc.save_as(&file).expect("save_as");
        assert!(!doc.is_dirty());
        assert!(!doc.is_autosave_dirty());
        assert!(!doc.needs_reload_from_disk());

        // Simulate external edit changing file length
        let mut raw = fs::read_to_string(&file).expect("read");
        raw.push_str("\n; external comment\n");
        fs::write(&file, raw).expect("write");
        assert!(doc.needs_reload_from_disk());
        doc.reload_from_disk().expect("reload");
        assert!(!doc.needs_reload_from_disk());
        assert!(calls.load(Ordering::Relaxed) >= 5);
    }

    #[test]
    fn revision_tracks_content_changes_and_ignores_selection() {
        let mut script = ScriptFile::new_default();
        let sec = script.ensure_events_section_mut();
        sec.insert_event(
            0,
            AssEvent::dialogue(AssTime::ZERO, AssTime::from_cs(200), "Line 0"),
        );
        sec.insert_event(
            1,
            AssEvent::dialogue(AssTime::from_cs(200), AssTime::from_cs(400), "Line 1"),
        );
        let mut doc = DocumentController::new(script);
        assert_eq!(doc.revision(), 0);
        assert_eq!(doc.non_text_revision(), 0);

        // Selection changes do not bump revision.
        doc.set_selection(Some(1), &[1]);
        assert_eq!(doc.revision(), 0);
        assert_eq!(doc.non_text_revision(), 0);

        // Consecutive same-line amend_text bumps revision() but not non_text_revision().
        doc.amend_text(1, "typing", "Line 1a").expect("amend 1");
        assert_eq!(doc.revision(), 1);
        assert_eq!(doc.non_text_revision(), 0);
        doc.amend_text(1, "typing", "Line 1ab").expect("amend 2");
        assert_eq!(doc.revision(), 2);
        assert_eq!(doc.non_text_revision(), 0);

        // Undo bumps both revision() and non_text_revision().
        let nt_before_undo = doc.non_text_revision();
        doc.undo().expect("undo");
        assert_eq!(doc.revision(), 3);
        assert!(doc.non_text_revision() > nt_before_undo);

        // Redo bumps both.
        let nt_before_redo = doc.non_text_revision();
        doc.redo().expect("redo");
        assert_eq!(doc.revision(), 4);
        assert!(doc.non_text_revision() > nt_before_redo);

        // Commit bumps both.
        let nt_before_commit = doc.non_text_revision();
        doc.commit(
            "insert",
            EditCommand::InsertEvent {
                index: 2,
                event: AssEvent::dialogue(AssTime::from_cs(400), AssTime::from_cs(600), "Line 2"),
            },
            CommitType::ORDER,
        )
        .expect("commit");
        assert_eq!(doc.revision(), 5);
        assert!(doc.non_text_revision() > nt_before_commit);
    }

    #[test]
    fn selection_clamps_on_delete_and_unrelated_amends_do_not_coalesce() {
        let mut script = ScriptFile::new_default();
        let sec = script.ensure_events_section_mut();
        sec.push_event(AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(100),
            "A",
        ));
        sec.push_event(AssEvent::dialogue(
            AssTime::from_cs(100),
            AssTime::from_cs(200),
            "B",
        ));
        let mut doc = DocumentController::new(script);

        // Out-of-bounds selection is clamped.
        doc.set_selection(Some(99), &[0, 99]);
        assert_eq!(doc.active_line(), Some(1));
        assert_eq!(doc.selection(), &[0, 1]);

        // Unrelated amend descriptions do not coalesce into one undo step.
        doc.amend_text(0, "typing", "A1").expect("a1");
        doc.amend_text(0, "spell replace", "A2").expect("a2");
        doc.flush_amend().expect("flush");
        assert_eq!(doc.undo_len(), 2);
        assert_eq!(doc.undo().expect("u1").as_deref(), Some("spell replace"));
        assert_eq!(doc.undo().expect("u2").as_deref(), Some("typing"));

        // Deleting active line clamps active_line and selection.
        let ev1 = doc.script().events().nth(1).unwrap().clone();
        doc.commit(
            "delete",
            EditCommand::DeleteEvent {
                index: 1,
                event: ev1,
            },
            CommitType::ORDER,
        )
        .expect("del");
        assert_eq!(doc.active_line(), Some(0));
        assert_eq!(doc.selection(), &[0]);
    }

    #[test]
    fn amend_time_start_end_merge_noop_and_undo_redo() {
        let mut script = ScriptFile::new_default();
        script
            .ensure_events_section_mut()
            .push_event(AssEvent::dialogue(
                AssTime::from_cs(100),
                AssTime::from_cs(300),
                "Timed",
            ));
        let mut doc = DocumentController::new(script);

        // Out-of-range index returns InvalidEventIndex.
        assert!(matches!(
            doc.amend_time(5, false, "timing", AssTime::from_cs(120)),
            Err(DocumentError::InvalidEventIndex(5))
        ));

        // Consecutive start-time amends merge into one undo step and preserve end time.
        doc.amend_time(0, false, "timing", AssTime::from_cs(120))
            .expect("start 1");
        doc.amend_time(0, false, "timing", AssTime::from_cs(150))
            .expect("start 2");
        doc.flush_amend().expect("flush start");
        assert_eq!(doc.undo_len(), 1);
        let ev = doc.script().events().next().expect("ev");
        assert_eq!(ev.start(), AssTime::from_cs(150));
        assert_eq!(ev.end(), AssTime::from_cs(300));

        // Switching to end-time amend flushes cleanly and preserves start time.
        doc.amend_time(0, true, "timing", AssTime::from_cs(350))
            .expect("end 1");
        doc.flush_amend().expect("flush end");
        assert_eq!(doc.undo_len(), 2);
        let ev = doc.script().events().next().expect("ev");
        assert_eq!(ev.start(), AssTime::from_cs(150));
        assert_eq!(ev.end(), AssTime::from_cs(350));

        // Undo/redo roundtrip restores both start and end accurately.
        doc.undo().expect("undo end");
        let ev = doc.script().events().next().expect("ev");
        assert_eq!(ev.start(), AssTime::from_cs(150));
        assert_eq!(ev.end(), AssTime::from_cs(300));
        doc.undo().expect("undo start");
        let ev = doc.script().events().next().expect("ev");
        assert_eq!(ev.start(), AssTime::from_cs(100));
        assert_eq!(ev.end(), AssTime::from_cs(300));
        doc.redo().expect("redo start");
        let ev = doc.script().events().next().expect("ev");
        assert_eq!(ev.start(), AssTime::from_cs(150));
        assert_eq!(ev.end(), AssTime::from_cs(300));

        // Amending back to original time and flushing creates no extra undo step.
        doc.amend_time(0, false, "timing", AssTime::from_cs(180))
            .expect("noop 1");
        doc.amend_time(0, false, "timing", AssTime::from_cs(150))
            .expect("noop 2");
        doc.flush_amend().expect("flush noop");
        assert_eq!(doc.undo_len(), 1);
    }

    #[test]
    fn sync_folds_to_script_surfaces_flush_amend_error() {
        let mut script = ScriptFile::new_default();
        script
            .ensure_events_section_mut()
            .push_event(AssEvent::dialogue(
                AssTime::from_cs(0),
                AssTime::from_cs(200),
                "Line 1",
            ));
        let mut doc = DocumentController::new(script);
        doc.amend_text(0, "typing", "Edited").expect("amend");
        // Shrink events directly via out-of-range delete in a corrupted amend state is prevented
        // during normal ops, so test valid flush propagation & dirty tracking when folds sync.
        doc.sync_folds_to_script(&[ass_core::FoldRange {
            start: 0,
            end: 0,
            collapsed: false,
            id: 1,
        }])
        .expect("valid flush succeeds");
        assert_eq!(doc.script().events().next().expect("ev").text(), "Edited");
    }

    #[test]
    fn try_sync_folds_to_script_noop_preserves_clean_state_saved_depth_and_pending_amend() {
        let mut script = ScriptFile::new_default();
        let sec = script.ensure_events_section_mut();
        sec.push_event(AssEvent::dialogue(
            AssTime::from_cs(0),
            AssTime::from_cs(200),
            "Line 0",
        ));
        sec.push_event(AssEvent::dialogue(
            AssTime::from_cs(200),
            AssTime::from_cs(400),
            "Line 1",
        ));
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("folds.ass");

        let mut doc = DocumentController::new(script);
        doc.save_as(&file).expect("save initial");
        assert!(!doc.is_dirty());
        let commit_before = doc.commit_id();
        let nt_before = doc.non_text_revision();

        // Syncing empty folds on a script with no folds must be a complete no-op.
        doc.try_sync_folds_to_script(&[]).expect("noop empty");
        assert!(!doc.is_dirty());
        assert!(!doc.is_autosave_dirty());
        assert_eq!(doc.saved_undo_depth, Some(0));
        assert_eq!(doc.commit_id(), commit_before);
        assert_eq!(doc.non_text_revision(), nt_before);

        // Syncing an existing fold must mark dirty, and syncing the identical fold again must be a no-op.
        let fold = ass_core::FoldRange {
            id: 1,
            start: 0,
            end: 1,
            collapsed: true,
        };
        doc.try_sync_folds_to_script(&[fold]).expect("add fold");
        assert!(doc.is_dirty());
        doc.save_as(&file).expect("save folded");
        assert!(!doc.is_dirty());
        let commit_after_save = doc.commit_id();
        let nt_after_save = doc.non_text_revision();

        // Active amend is NOT flushed prematurely when folds are unchanged.
        doc.amend_text(0, "typing", "Line 0 edit").expect("amend");
        let commit_amid_amend = doc.commit_id();
        doc.try_sync_folds_to_script(&[fold]).expect("noop fold");
        assert!(doc.amended_text_line().is_some());
        assert_eq!(doc.commit_id(), commit_amid_amend);
        assert_eq!(doc.non_text_revision(), nt_after_save);

        // Once flushed and saved cleanly, another no-op fold sync leaves saved_undo_depth intact.
        doc.save_as(&file).expect("save after amend");
        let saved_depth = doc.saved_undo_depth;
        assert!(saved_depth.is_some());
        doc.try_sync_folds_to_script(&[fold]).expect("noop again");
        assert!(!doc.is_dirty());
        assert_eq!(doc.saved_undo_depth, saved_depth);
        assert_ne!(commit_after_save, 0);
    }

    #[test]
    fn set_selection_and_try_set_selection_handle_flush_amend_errors() {
        let mut script = ScriptFile::new_default();
        let sec = script.ensure_events_section_mut();
        sec.push_event(AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(100),
            "Line 0",
        ));
        sec.push_event(AssEvent::dialogue(
            AssTime::from_cs(100),
            AssTime::from_cs(200),
            "Line 1",
        ));
        let mut doc = DocumentController::new(script);
        doc.amend_text(1, "typing", "Line 1 edited").expect("amend");
        // Corrupt backing events count directly to simulate an out-of-range flush failure.
        doc.script.events_section_mut().unwrap().remove_event(1);

        let err = doc.try_set_selection(Some(0), &[0]).unwrap_err();
        assert!(matches!(err, DocumentError::Ass(_)));

        doc.set_selection(Some(0), &[0]);
        let recorded = doc.take_last_flush_error();
        assert!(recorded.is_some(), "flush error must not be discarded");
        assert!(doc.take_last_flush_error().is_none());
    }

    #[test]
    fn instance_id_and_commit_id_are_unique_and_nonzero_after_mark_recovered_dirty() {
        let mut d1 = DocumentController::new(ScriptFile::new_default());
        let mut d2 = DocumentController::new(ScriptFile::new_default());
        assert_ne!(d1.instance_id(), 0);
        assert_ne!(d2.instance_id(), 0);
        assert_ne!(d1.instance_id(), d2.instance_id());
        assert_ne!(d1.commit_id(), 0);
        assert_ne!(d2.commit_id(), 0);
        assert_ne!(d1.commit_id(), d2.commit_id());

        d1.mark_recovered_dirty();
        d2.mark_recovered_dirty();
        assert_ne!(d1.commit_id(), 0);
        assert_ne!(d2.commit_id(), 0);
        assert_ne!(d1.commit_id(), d2.commit_id());
        assert!(d1.is_dirty());
        assert!(d2.is_dirty());
    }

    #[test]
    fn fold_sync_and_modify_event_undo_back_to_saved_point_clears_dirty() {
        let mut script = ScriptFile::new_default();
        let sec = script.ensure_events_section_mut();
        sec.push_event(AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(100),
            "Line 0",
        ));
        sec.push_event(AssEvent::dialogue(
            AssTime::from_cs(100),
            AssTime::from_cs(200),
            "Line 1",
        ));
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("fold_undo.ass");

        let mut doc = DocumentController::new(script);
        doc.save_as(&file).expect("save initial");
        assert!(!doc.is_dirty());

        let fold1 = ass_core::FoldRange {
            id: 1,
            start: 0,
            end: 1,
            collapsed: false,
        };
        doc.try_sync_folds_to_script(&[fold1]).expect("add fold 1");
        assert!(doc.is_dirty());
        assert!(
            doc.script()
                .events()
                .next()
                .expect("ev0")
                .text()
                .starts_with("{=1}")
        );

        let before_ev = doc.script().events().next().expect("ev0").clone();
        let mut after_ev = before_ev.clone();
        after_ev.set_text("{=1}Modified 0");
        doc.commit(
            "modify event",
            EditCommand::ModifyEvent {
                index: 0,
                before: Box::new(before_ev),
                after: Box::new(after_ev),
            },
            CommitType::TEXT,
        )
        .expect("modify event");
        assert!(doc.is_dirty());

        // Undo ModifyEvent -> still dirty because fold 1 was added after save.
        assert!(doc.undo().expect("undo modify").is_some());
        assert!(doc.is_dirty());
        assert_eq!(
            doc.script().events().next().expect("ev0").text(),
            "{=1}Line 0"
        );

        // Undo fold sync -> back to exact save point => is_dirty() == false!
        assert!(doc.undo().expect("undo fold").is_some());
        assert!(
            !doc.is_dirty(),
            "undoing fold back to save point must clear dirty"
        );
        assert_eq!(doc.script().events().next().expect("ev0").text(), "Line 0");
        assert_eq!(
            ass_core::extract_folds(doc.script()),
            [] as [ass_core::FoldRange; 0]
        );

        // Redo restores fold and edit cleanly.
        assert!(doc.redo().expect("redo fold").is_some());
        assert!(doc.is_dirty());
        assert_eq!(
            doc.script().events().next().expect("ev0").text(),
            "{=1}Line 0"
        );
        assert!(doc.redo().expect("redo modify").is_some());
        assert_eq!(
            doc.script().events().next().expect("ev0").text(),
            "{=1}Modified 0"
        );
    }

    #[test]
    fn disk_stamp_shares_bounded_bytes_and_checks_same_stamp_edits_on_both_paths() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("same-stamp.ass");
        for len in [
            0,
            COMPARE_CHUNK,
            COMPARE_CHUNK + 1,
            MAX_STAMP_BYTES,
            MAX_STAMP_BYTES + 1,
        ] {
            // Include non-UTF-8 bytes: the stamp must refer to the encoded file, not decoded text.
            fs::write(&path, vec![0x82; len]).expect("seed");
            let (bytes, stamp) = DiskStamp::read(&path).expect("read");
            if let DiskContent::Exact(snapshot) = &stamp.content {
                assert!(len <= MAX_STAMP_BYTES);
                assert!(Arc::ptr_eq(&bytes, snapshot));
            } else {
                assert!(len > MAX_STAMP_BYTES);
                assert_eq!(Arc::strong_count(&bytes), 1);
            }
            assert!(stamp.matches_path(&path).expect("unchanged"));
            if len == 0 {
                continue;
            }
            let mut edited = Arc::unwrap_or_clone(bytes);
            edited[len - 1] ^= 1;
            fs::write(&path, edited).expect("external edit");
            fs::File::options()
                .write(true)
                .open(&path)
                .expect("open")
                .set_modified(stamp.modified.expect("mtime"))
                .expect("preserve mtime");
            assert!(stamp.matches_metadata(&fs::metadata(&path).expect("stat")));
            assert!(!stamp.matches_path(&path).expect("changed tail"));
        }
    }

    #[test]
    fn disk_stamp_does_not_retain_oversized_serializer_allocations() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("small.ass");
        let mut bytes = Vec::with_capacity(MAX_STAMP_BYTES + 1);
        bytes.extend_from_slice(b"[Script Info]");
        fs::write(&path, &bytes).expect("seed");
        let stamp = DiskStamp::from_bytes(&fs::metadata(&path).expect("stat"), bytes);
        let DiskContent::Exact(snapshot) = &stamp.content else {
            panic!("short output should use exact comparison");
        };
        assert!(snapshot.capacity() <= MAX_STAMP_BYTES);
        assert!(stamp.matches_path(&path).expect("unchanged"));
    }

    #[test]
    fn save_as_records_post_rename_disk_stamp_and_retries_transient_lock() {
        let mut script = ScriptFile::new_default();
        script
            .ensure_events_section_mut()
            .push_event(AssEvent::dialogue(
                AssTime::ZERO,
                AssTime::from_cs(100),
                "Saved line",
            ));
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("stamp.ass");

        let mut doc = DocumentController::new(script);
        doc.save_as(&file).expect("initial save_as");
        let (_, real_stamp) = DiskStamp::read(&file).expect("real stamp");
        assert_eq!(doc.last_disk_stamp, Some(real_stamp));
        assert!(!doc.needs_reload_from_disk());

        doc.amend_text(0, "typing", "Updated saved line")
            .expect("amend");
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt as _;
            let held = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .share_mode(3)
                .open(&file)
                .expect("lock file");
            let started = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let started_bg = std::sync::Arc::clone(&started);
            let releaser = std::thread::spawn(move || {
                started_bg.store(true, std::sync::atomic::Ordering::Release);
                std::thread::sleep(std::time::Duration::from_millis(15));
                drop(held);
            });
            while !started.load(std::sync::atomic::Ordering::Acquire) {
                std::thread::yield_now();
            }
            doc.save_as(&file).expect("save_as retries transient lock");
            releaser.join().expect("join releaser");
        }
        #[cfg(not(windows))]
        doc.save_as(&file).expect("save_as");

        let (_, post_stamp) = DiskStamp::read(&file).expect("post stamp");
        assert_eq!(doc.last_disk_stamp, Some(post_stamp));
        assert!(!doc.needs_reload_from_disk());
    }

    #[test]
    fn empty_bulk_cmds_fonts_revision_presorted_selection_encoding_meta_and_pending_snapshot() {
        let mut script = ScriptFile::new_default();
        let sec = script.ensure_events_section_mut();
        for i in 0..5u32 {
            sec.push_event(AssEvent::dialogue(
                AssTime::from_cs(i * 100),
                AssTime::from_cs(i * 100 + 50),
                format!("Line {i}"),
            ));
        }
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("sjis.ass");
        let mut doc = DocumentController::new(script);

        // 1. #69: empty bulk commands must be ignored without clearing redo or marking dirty.
        doc.commit(
            "real",
            EditCommand::ModifyEventText {
                index: 0,
                before: "Line 0".to_owned(),
                after: "Edited".to_owned(),
            },
            CommitType::TEXT,
        )
        .expect("commit real");
        doc.undo().expect("undo real");
        assert!(!doc.is_dirty());
        assert!(doc.can_redo());

        for empty in [
            EditCommand::ModifyEventTimes(Vec::new()),
            EditCommand::InsertEvents(Vec::new()),
            EditCommand::DeleteEvents(Vec::new()),
        ] {
            doc.commit("noop", empty, CommitType::TIMES).expect("empty");
            assert!(!doc.is_dirty());
            assert!(doc.can_redo());
        }

        // 2. #113: fonts_revision ignores TEXT/TIMES and bumps only on ATTACHMENTS.
        let fonts_rev0 = doc.fonts_revision();
        doc.amend_time(0, true, "drag", AssTime::from_cs(80))
            .expect("amend time");
        doc.flush_amend().expect("flush time");
        assert_eq!(doc.fonts_revision(), fonts_rev0);

        let attach_cmd =
            ass_core::build_attach_many_command(doc.script(), &[("Test.ttf", &b"ttf"[..])]);
        doc.commit("attach font", attach_cmd, CommitType::ATTACHMENTS)
            .expect("attach");
        let fonts_rev1 = doc.fonts_revision();
        assert_eq!(fonts_rev1, fonts_rev0 + 1);
        doc.undo().expect("undo attach");
        assert_eq!(doc.fonts_revision(), fonts_rev1 + 1);

        // 3. #131: set_selection_presorted sets sorted slice cleanly without sorting overhead.
        doc.set_selection_presorted(Some(4), vec![0, 1, 2, 3, 4]);
        assert_eq!(doc.active_line(), Some(4));
        assert_eq!(doc.selection(), &[0, 1, 2, 3, 4]);

        // 4. #56: snapshot_script_with_pending_amend reflects live typing without incrementing undo_len().
        let undo_before = doc.undo_len();
        doc.amend_text(0, "typing", "Live unsaved text")
            .expect("amend live");
        let snap = doc.snapshot_script_with_pending_amend();
        assert_eq!(snap.events().next().unwrap().text(), "Live unsaved text");
        assert_eq!(doc.undo_len(), undo_before);
        assert_eq!(doc.script().events().next().unwrap().text(), "Line 0");

        // 5. #57: encoding metadata + encoding-preserving save roundtrips cleanly.
        doc.flush_amend().expect("flush");
        let enc_bytes = b"[Script Info]\nScriptType: v4.00+\n".to_vec();
        doc.save_encoded_bytes_with_durability(&path, enc_bytes, "Shift_JIS", false, false)
            .expect("save encoded");
        assert_eq!(doc.encoding(), "Shift_JIS");
        assert!(!doc.has_bom());
        assert!(!doc.is_dirty());
        let (_, stamp) = DiskStamp::read(&path).expect("stamp");
        doc.associate_open_file_with_metadata(
            &path,
            stamp,
            "Shift_JIS",
            false,
            vec![ass_core::ParseWarning {
                line: 1,
                message: "warn".to_owned(),
            }],
        );
        assert_eq!(doc.encoding(), "Shift_JIS");
        assert_eq!(doc.last_load_warnings().len(), 1);

        // 6. #131-ui: select_all_rows selects 0..count presorted while preserving active_line.
        doc.set_selection_presorted(Some(3), vec![3]);
        doc.select_all_rows();
        assert_eq!(doc.active_line(), Some(3));
        assert_eq!(doc.selection(), &[0, 1, 2, 3, 4]);
    }

    #[test]
    fn h02_02_opus_03_pre_save_encoding_check_is_non_destructive_and_preserves_dirty() {
        let dir = tempfile::tempdir().expect("tempdir");
        let dest = dir.path().join("cp1252.ass");
        let original = b"[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,Hello\n";
        fs::write(&dest, original).expect("seed");

        let mut doc = DocumentController::open_file(&dest).expect("open");
        doc.set_encoding_metadata("Windows-1252", false);
        doc.amend_text(0, "typing", "日本語テスト")
            .expect("amend jp");

        // Pre-save lossless check must reject unmappable chars BEFORE touching disk or dirty state.
        let check_err = doc.check_save_encoding_lossless(None);
        assert!(matches!(
            check_err,
            Err(DocumentError::SubtitleFormat(
                SubtitleFormatError::UnmappableCharacters { .. }
            ))
        ));
        let strict_err = doc.save_as_strict(&dest, "Windows-1252", false, false);
        assert!(matches!(
            strict_err,
            Err(DocumentError::SubtitleFormat(
                SubtitleFormatError::UnmappableCharacters { .. }
            ))
        ));
        assert!(
            doc.is_dirty(),
            "failed strict encoding save must keep dirty=true"
        );
        assert_eq!(
            fs::read(&dest).expect("disk unchanged"),
            original,
            "destination file on disk must remain 100% untouched"
        );

        // Switching target encoding to UTF-8 succeeds strictly with BOM tracking.
        doc.check_save_encoding_lossless(Some("Unicode (UTF-8)"))
            .expect("utf-8 alias lossless");
        doc.save_as_strict(&dest, "Unicode (UTF-8)", true, false)
            .expect("strict save utf8");
        assert!(!doc.is_dirty());
        assert!(doc.has_bom());
        assert!(doc.script().has_bom);
        assert_eq!(doc.detected_encoding(), "Unicode (UTF-8)");
    }

    #[test]
    fn h02_05_encoding_and_bom_metadata_preserved_across_load_reload_and_save() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("bom_test.ass");
        let payload = "\u{FEFF}[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,Test\n";
        fs::write(&file, payload.as_bytes()).expect("write bom ass");

        let mut doc = DocumentController::open_file(&file).expect("open");
        assert!(doc.has_bom());
        assert!(doc.script().has_bom);
        assert_eq!(doc.encoding(), "UTF-8");
        assert_eq!(doc.detected_encoding(), "UTF-8");

        // mark_saved_at_with_bom updates encoding, detected_encoding, and both BOM flags.
        doc.mark_saved_at_with_bom(&file, "UTF-16LE", true, None);
        assert_eq!(doc.encoding(), "UTF-16LE");
        assert_eq!(doc.detected_encoding(), "UTF-16LE");
        assert!(doc.has_bom());
        assert!(doc.script().has_bom);

        // reload_from_disk refreshes encoding & has_bom from disk bytes.
        fs::write(&file, b"[Script Info]\nScriptType: v4.00+\n").expect("write no-bom");
        doc.reload_from_disk().expect("reload");
        assert!(!doc.has_bom());
        assert!(!doc.script().has_bom);
        assert_eq!(doc.detected_encoding(), "UTF-8");
    }

    #[test]
    fn bug_s2_3_commit_coalesced_merges_typing_burst_into_single_undo_step() {
        let mut script = ScriptFile::new_default();
        script
            .ensure_events_section_mut()
            .push_event(AssEvent::dialogue(
                AssTime::ZERO,
                AssTime::from_cs(200),
                "Line",
            ));
        let mut doc = DocumentController::new(script);

        // Typing "karaoke" one character at a time into Effect must coalesce into 1 undo step.
        for typed in ["k", "ka", "kar", "kara", "karao", "karaok", "karaoke"] {
            let before = doc
                .script()
                .events_section()
                .and_then(|s| s.get_event(0))
                .expect("ev0")
                .clone();
            let mut after = before.clone();
            after.set_effect(typed.to_owned());
            let _ = doc
                .commit_coalesced(
                    "change effect",
                    EditCommand::ModifyEvent {
                        index: 0,
                        before: Box::new(before),
                        after: Box::new(after),
                    },
                    CommitType::TEXT,
                )
                .expect("commit_coalesced");
        }
        assert_eq!(doc.undo_len(), 1);
        assert_eq!(doc.undo_description(), Some("change effect"));

        // Switching description ("change actor") starts a distinct 2nd undo step.
        let before = doc
            .script()
            .events_section()
            .and_then(|s| s.get_event(0))
            .expect("ev0")
            .clone();
        let mut after = before.clone();
        after.set_name("Alice".to_owned());
        let _ = doc
            .commit_coalesced(
                "change actor",
                EditCommand::ModifyEvent {
                    index: 0,
                    before: Box::new(before),
                    after: Box::new(after),
                },
                CommitType::TEXT,
            )
            .expect("commit_coalesced actor");
        assert_eq!(doc.undo_len(), 2);

        // First undo clears Actor; second undo clears all of "karaoke" in one step.
        assert!(doc.undo().expect("undo actor").is_some());
        assert_eq!(
            doc.script()
                .events_section()
                .unwrap()
                .get_event(0)
                .unwrap()
                .name(),
            ""
        );
        assert_eq!(
            doc.script()
                .events_section()
                .unwrap()
                .get_event(0)
                .unwrap()
                .effect(),
            "karaoke"
        );
        assert!(doc.undo().expect("undo effect").is_some());
        assert_eq!(
            doc.script()
                .events_section()
                .unwrap()
                .get_event(0)
                .unwrap()
                .effect(),
            ""
        );
    }

    #[test]
    fn opus_04_09_coalescing_breaks_at_save_and_selection_and_has_redo_entries() {
        let mut script = ScriptFile::new_default();
        let sec = script.ensure_events_section_mut();
        sec.push_event(AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(200),
            "Line 0",
        ));
        sec.push_event(AssEvent::dialogue(
            AssTime::from_cs(200),
            AssTime::from_cs(400),
            "Line 1",
        ));
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("coalesce_save.ass");
        let mut doc = DocumentController::new(script);
        doc.save_as(&file).expect("init save");

        let commit_actor = |doc: &mut DocumentController, actor: &str| {
            let before = doc
                .script()
                .events_section()
                .unwrap()
                .get_event(0)
                .unwrap()
                .clone();
            let mut after = before.clone();
            after.set_name(actor.to_owned());
            doc.commit_coalesced(
                "change actor",
                EditCommand::ModifyEvent {
                    index: 0,
                    before: Box::new(before),
                    after: Box::new(after),
                },
                CommitType::TEXT,
            )
            .expect("commit_coalesced");
        };

        // Type "A" -> "AB", save without leaving field, then type "ABC".
        commit_actor(&mut doc, "A");
        commit_actor(&mut doc, "AB");
        assert_eq!(doc.undo_len(), 1);
        doc.save_as(&file).expect("save AB");
        assert!(!doc.is_dirty());

        commit_actor(&mut doc, "ABC");
        assert_eq!(
            doc.undo_len(),
            2,
            "typing after save must start a new undo entry instead of overwriting saved step"
        );
        assert!(doc.is_dirty());

        // Undo returns to saved "AB" cleanly (!is_dirty), redo returns to unsaved "ABC" (is_dirty).
        assert!(doc.undo().expect("undo ABC").is_some());
        assert_eq!(
            doc.script()
                .events_section()
                .unwrap()
                .get_event(0)
                .unwrap()
                .name(),
            "AB"
        );
        assert!(!doc.is_dirty());

        assert!(doc.redo().expect("redo ABC").is_some());
        assert_eq!(
            doc.script()
                .events_section()
                .unwrap()
                .get_event(0)
                .unwrap()
                .name(),
            "ABC"
        );
        assert!(doc.is_dirty());

        // Selection switch breaks coalescing.
        doc.set_selection(Some(1), &[1]);
        commit_actor(&mut doc, "ABCD");
        assert_eq!(doc.undo_len(), 3);

        // Opus #9: has_redo_entries reflects undo stack redo entries even while amend_text is active.
        doc.undo().expect("undo ABCD");
        assert!(doc.can_redo());
        assert!(doc.has_redo_entries());
        doc.amend_text(0, "typing", "Temporary").expect("amend");
        assert!(!doc.can_redo());
        assert!(doc.has_redo_entries());
        doc.amend_text(0, "typing", "Line 0").expect("revert amend");
        doc.flush_amend().expect("noop flush");
        assert!(doc.can_redo());
        assert!(doc.has_redo_entries());
        assert!(doc.disk_stamp().is_some());
    }

    #[test]
    fn w19_n1_colour_pick_preview_discarded_on_selection_undo_redo_commit() {
        let mut script = ScriptFile::new_default();
        let evs = script.ensure_events_section_mut();
        evs.push_event(ass_core::AssEvent::dialogue(
            AssTime::from_cs(0),
            AssTime::from_cs(100),
            "Line 0".to_owned(),
        ));
        evs.push_event(ass_core::AssEvent::dialogue(
            AssTime::from_cs(100),
            AssTime::from_cs(200),
            "Line 1".to_owned(),
        ));
        let mut doc = DocumentController::new(script);
        doc.set_selection(Some(0), &[0]);
        assert!(!doc.is_dirty());

        // Live preview on clean file, then switch selection to line 1.
        doc.amend_text(0, "colour_pick", r"{\c&H112233&}Line 0")
            .expect("amend");
        doc.set_selection(Some(1), &[1]);
        assert!(!doc.is_dirty(), "clean file must stay clean");
        assert_eq!(doc.undo_len(), 0, "preview must not push undo");
        assert_eq!(doc.effective_event_text(0), Some("Line 0"));

        // Commit real edit, undo it (so redo is available), preview colour, then redo.
        doc.commit(
            "real edit",
            EditCommand::ModifyEventText {
                index: 0,
                before: "Line 0".to_owned(),
                after: "Real edit".to_owned(),
            },
            CommitType::TEXT,
        )
        .expect("commit");
        assert!(doc.undo().expect("undo").is_some());
        assert!(doc.can_redo());
        assert!(!doc.is_dirty());

        doc.amend_text(0, "colour_pick", r"{\c&H445566&}Line 0")
            .expect("amend");
        assert!(
            doc.redo().expect("redo").is_some(),
            "redo must not be cleared"
        );
        assert_eq!(doc.effective_event_text(0), Some("Real edit"));
        assert_eq!(doc.undo_len(), 1);
    }

    #[test]
    fn w19_n1_flush_never_commits_preview_and_accept_is_one_undo_step() {
        let mut script = ScriptFile::new_default();
        script
            .ensure_events_section_mut()
            .push_event(ass_core::AssEvent::dialogue(
                AssTime::from_cs(0),
                AssTime::from_cs(100),
                "Line 0".to_owned(),
            ));
        let mut doc = DocumentController::new(script);
        let preview = r"{\c&H112233&}Line 0";
        let cid = doc.amend_text(0, "colour_pick", preview).expect("amend");

        doc.flush_amend().expect("flush");
        assert_eq!(doc.undo_len(), 0, "a flush must not commit the preview");
        assert_eq!(doc.commit_id(), cid, "the dialog must stay valid");
        assert_eq!(doc.effective_event_text(0), Some(preview));

        doc.commit_colour_preview().expect("accept");
        assert_eq!(doc.undo_len(), 1);
        assert_eq!(doc.effective_event_text(0), Some(preview));
        assert!(doc.undo().expect("undo").is_some());
        assert_eq!(doc.effective_event_text(0), Some("Line 0"));
        assert!(!doc.is_dirty());
    }

    #[test]
    fn w19_h18_into_script_folds_pending_amend_and_preserves_extradata() {
        let mut script = ScriptFile::new_default();
        script
            .ensure_events_section_mut()
            .push_event(ass_core::AssEvent::dialogue(
                AssTime::from_cs(0),
                AssTime::from_cs(100),
                "{=7}Original".to_owned(),
            ));
        let mut doc = DocumentController::new(script);
        doc.amend_text(0, "typing", "Edited").expect("amend");
        let owned = doc.into_script();
        let ev0 = owned
            .events_section()
            .and_then(|s| s.get_event(0))
            .expect("ev0");
        assert_eq!(ev0.text(), "{=7}Edited");
    }
}

#[cfg(test)]
mod sparse_backing_tests {
    use super::*;

    fn labelled_script(label: char) -> ScriptFile {
        let mut script = ScriptFile::new_default();
        script
            .ensure_events_section_mut()
            .push_event(ass_core::AssEvent::dialogue(
                ass_core::AssTime::ZERO,
                ass_core::AssTime::from_cs(100),
                label.to_string().repeat(4096),
            ));
        script
    }

    #[test]
    fn sparse_import_keeps_the_ass_history_layout() {
        assert_eq!(std::mem::size_of::<UndoHistory>(), 72);
    }

    #[test]
    fn sparse_import_document_hot_field_offsets() {
        use std::mem::{offset_of, size_of};
        eprintln!(
            "DOC_LAYOUT size={} script={} undo={} descs={} desc_cursor={} saved_undo_depth={} commit_id={} dirty={} listeners={}",
            size_of::<DocumentController>(),
            offset_of!(DocumentController, script),
            offset_of!(DocumentController, undo),
            offset_of!(DocumentController, descs),
            offset_of!(DocumentController, desc_cursor),
            offset_of!(DocumentController, saved_undo_depth),
            offset_of!(DocumentController, commit_id),
            offset_of!(DocumentController, dirty),
            offset_of!(DocumentController, listeners),
        );
        // Recorded from exact Windows x64 main dd39331 with the repository's pinned toolchain.
        assert_eq!(size_of::<Option<Vec<DocumentColdData>>>(), 24);
        assert_eq!(offset_of!(DocumentController, cold), 496);
        assert_eq!(size_of::<DocumentController>(), 592);
        assert_eq!(
            [
                offset_of!(DocumentController, script),
                offset_of!(DocumentController, undo),
                offset_of!(DocumentController, descs),
                offset_of!(DocumentController, desc_cursor),
                offset_of!(DocumentController, saved_undo_depth),
                offset_of!(DocumentController, commit_id),
                offset_of!(DocumentController, dirty),
                offset_of!(DocumentController, listeners),
            ],
            [208, 264, 336, 552, 16, 528, 584, 136],
        );
    }

    #[test]
    fn sparse_import_keeps_the_baseline_description_layout() {
        assert_eq!(std::mem::size_of::<DescEntry>(), 32);
        eprintln!(
            "UNDO_LAYOUT DescEntry={} UndoDescription={}",
            std::mem::size_of::<DescEntry>(),
            std::mem::size_of::<UndoDescription>()
        );
    }

    #[test]
    fn ordinary_structural_and_empty_batch_remain_normal_undo_steps() {
        let mut doc = DocumentController::new(labelled_script('A'));
        assert!(doc.undo().expect("empty history").is_none());
        let event = ass_core::AssEvent::dialogue(
            AssTime::from_cs(100),
            AssTime::from_cs(200),
            "ordinary second row".to_owned(),
        );
        doc.commit(
            "add ordinary row",
            EditCommand::InsertEvent { index: 1, event },
            CommitType::ORDER,
        )
        .expect("ordinary structural edit");
        assert_eq!(doc.script().events().count(), 2);
        assert_eq!(
            doc.undo().expect("structural undo").as_deref(),
            Some("add ordinary row")
        );
        assert_eq!(doc.script().events().count(), 1);
        assert_eq!(
            doc.redo().expect("structural redo").as_deref(),
            Some("add ordinary row")
        );
        assert_eq!(doc.script().events().count(), 2);

        // The public commit path deliberately ignores empty batches.
        let id = doc.commit_id;
        let before = (
            doc.desc_cursor,
            doc.undo.undo_len(),
            doc.undo.redo_len(),
            doc.dirty,
        );
        assert_eq!(
            doc.commit(
                "ignored empty batch",
                EditCommand::Batch(Vec::new()),
                CommitType::ORDER,
            )
            .expect("empty commit"),
            id
        );
        assert_eq!(
            (
                doc.desc_cursor,
                doc.undo.undo_len(),
                doc.undo.redo_len(),
                doc.dirty,
            ),
            before
        );

        // Seed a plain empty history entry without the external reservation. This
        // tests the stock history path independently of commit's no-op filter.
        doc.undo
            .execute(&mut doc.script, EditCommand::Batch(Vec::new()))
            .expect("insert synthetic plain history entry");
        doc.descs.push_back(DescEntry {
            desc: UndoDescription::from_str_slice("ordinary empty batch"),
            commit_type: CommitType::ORDER,
        });
        doc.desc_cursor = doc.descs.len();
        assert_eq!(
            doc.undo_with_backing_change()
                .expect("empty-batch backing-aware undo")
                .map(|(desc, changed)| (String::from(desc), changed)),
            Some(("ordinary empty batch".to_owned(), false))
        );
        assert_eq!(
            doc.redo_with_backing_change()
                .expect("empty-batch backing-aware redo")
                .map(|(desc, changed)| (String::from(desc), changed)),
            Some(("ordinary empty batch".to_owned(), false))
        );
        assert_eq!(
            doc.undo().expect("empty-batch undo").as_deref(),
            Some("ordinary empty batch")
        );
        assert_eq!(
            (doc.desc_cursor, doc.undo.undo_len(), doc.undo.redo_len()),
            (1, 1, 1)
        );
        assert_eq!(
            doc.redo().expect("empty-batch redo").as_deref(),
            Some("ordinary empty batch")
        );
        assert_eq!(
            (doc.desc_cursor, doc.undo.undo_len(), doc.undo.redo_len()),
            (2, 2, 0)
        );
        assert_eq!(doc.script().events().count(), 2);
        assert!(doc.imported_script_identity().is_none());
    }

    #[test]
    fn sparse_import_marker_never_reaches_document_listeners() {
        struct Capture(std::sync::Arc<std::sync::atomic::AtomicU32>);
        impl DocumentListener for Capture {
            fn on_document_changed(&mut self, event: ChangeNotification) {
                self.0.store(event.commit_type.bits(), Ordering::Relaxed);
            }
        }
        let mut doc = DocumentController::new(labelled_script('A'));
        let seen = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
        doc.add_listener(Box::new(Capture(seen.clone())));
        doc.replace_script_as_import(labelled_script('B'), "import B", "A", None, "B".into())
            .expect("import B");
        assert_eq!(seen.load(Ordering::Relaxed), CommitType::EVERYTHING.bits());
        let (undo_desc, undo_changed) = doc
            .undo_with_backing_change()
            .expect("undo B")
            .expect("step");
        assert_eq!(undo_desc, "import B");
        assert!(undo_changed);
        assert_eq!(seen.load(Ordering::Relaxed), CommitType::EVERYTHING.bits());
        let (redo_desc, redo_changed) = doc
            .redo_with_backing_change()
            .expect("redo B")
            .expect("step");
        assert_eq!(redo_desc, "import B");
        assert!(redo_changed);
        assert_eq!(seen.load(Ordering::Relaxed), CommitType::EVERYTHING.bits());
    }

    #[test]
    fn sparse_import_missing_backing_does_not_advance_either_cursor() {
        struct CountCalls(std::sync::Arc<std::sync::atomic::AtomicUsize>);
        impl DocumentListener for CountCalls {
            fn on_document_changed(&mut self, _event: ChangeNotification) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }
        let mut doc = DocumentController::new(labelled_script('A'));
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        doc.add_listener(Box::new(CountCalls(calls.clone())));
        doc.replace_script_as_import(labelled_script('B'), "import B", "A", None, "B".into())
            .expect("import B");
        let calls_before = calls.load(Ordering::Relaxed);
        let before = doc.commit_id;
        let backing = doc
            .take_script_backings()
            .expect("retain backing for repair");
        assert!(matches!(
            doc.undo_with_backing_change(),
            Err(DocumentError::MissingImportedScriptBacking)
        ));
        assert_eq!(calls.load(Ordering::Relaxed), calls_before);
        assert_eq!(doc.desc_cursor, 1);
        assert_eq!(doc.undo.undo_len(), 1);
        assert_eq!(doc.commit_id, before);
        assert_eq!(
            doc.script().events().next().expect("B").text(),
            "B".repeat(4096)
        );
        doc.set_script_backings(backing);
        assert!(
            doc.undo_with_backing_change()
                .expect("recover after returning backing")
                .expect("step")
                .1
        );
        assert_eq!(
            doc.script().events().next().expect("A").text(),
            "A".repeat(4096)
        );
    }

    #[test]
    fn sparse_import_rejects_plain_batch_and_missing_redo_backing_without_moving_cursors() {
        let mut doc = DocumentController::new(labelled_script('A'));
        doc.replace_script_as_import(labelled_script('B'), "import B", "A", None, "B".into())
            .expect("import B");
        assert!(
            doc.undo_with_backing_change()
                .expect("valid undo")
                .expect("step")
                .1
        );
        let before = doc.commit_id;
        let backing = doc
            .take_script_backings()
            .expect("retain backing for repair");
        assert!(matches!(
            doc.redo_with_backing_change(),
            Err(DocumentError::MissingImportedScriptBacking)
        ));
        assert_eq!(
            (doc.desc_cursor, doc.undo.undo_len(), doc.undo.redo_len()),
            (0, 0, 1)
        );
        assert_eq!(doc.commit_id, before);
        assert_eq!(
            doc.script().events().next().expect("A").text(),
            "A".repeat(4096)
        );

        doc.set_script_backings(backing);
        assert!(
            doc.redo_with_backing_change()
                .expect("valid redo")
                .expect("step")
                .1
        );
        // A plain empty batch at the same cursor is not the accounted import marker.
        doc.undo = UndoHistory::default();
        doc.undo
            .execute(&mut doc.script, EditCommand::Batch(Vec::new()))
            .expect("plain batch");
        let used = doc.undo.used_bytes();
        let before = doc.commit_id;
        assert!(matches!(
            doc.undo_with_backing_change(),
            Err(DocumentError::MissingImportedScriptBacking)
        ));
        assert_eq!(
            (doc.desc_cursor, doc.undo.undo_len(), doc.undo.redo_len()),
            (1, 1, 0)
        );
        assert_eq!(doc.undo.used_bytes(), used);
        assert_eq!(doc.commit_id, before);
        assert_eq!(
            doc.script().events().next().expect("B").text(),
            "B".repeat(4096)
        );
        assert_eq!(doc.imported_script_identity(), Some(("B", None)));
    }

    #[test]
    fn sparse_import_rejects_wrong_charge_without_changing_either_side() {
        let mut doc = DocumentController::new(labelled_script('A'));
        doc.replace_script_as_import(labelled_script('B'), "import B", "A", None, "B".into())
            .expect("import B");

        for redo in [false, true] {
            let state = |doc: &DocumentController| {
                (
                    (
                        doc.desc_cursor,
                        doc.undo.undo_len(),
                        doc.undo.redo_len(),
                        doc.undo.used_bytes(),
                    ),
                    (
                        doc.instance_id,
                        doc.commit_id,
                        doc.selection_revision,
                        doc.non_text_revision,
                        doc.fonts_revision,
                    ),
                    (doc.dirty, doc.autosave_dirty),
                )
            };
            let before = state(&doc);
            let entry = doc
                .script_backings_mut()
                .expect("script history")
                .entries
                .get_mut(&0)
                .expect("inactive backing");
            let reservation = entry.accounted_script_bytes;
            entry.accounted_script_bytes += 1;
            let result = if redo {
                doc.redo_with_backing_change()
            } else {
                doc.undo_with_backing_change()
            };
            assert!(matches!(
                result,
                Err(DocumentError::MissingImportedScriptBacking)
            ));
            assert_eq!(state(&doc), before);
            let (label, expected) = if redo { ("A", 'A') } else { ("B", 'B') };
            assert_eq!(doc.imported_script_identity(), Some((label, None)));
            assert_eq!(
                doc.script().events().next().expect("unchanged").text(),
                expected.to_string().repeat(4096)
            );

            doc.script_backings_mut()
                .expect("script history")
                .entries
                .get_mut(&0)
                .expect("inactive backing")
                .accounted_script_bytes = reservation;
            let retry = if redo {
                doc.redo_with_backing_change()
            } else {
                doc.undo_with_backing_change()
            };
            let (desc, changed) = retry.expect("retry with correct charge").expect("step");
            assert_eq!(desc, "import B");
            assert!(changed);
        }
    }

    #[test]
    fn sparse_cold_slot_keeps_flush_error_and_import_independently_until_reload() {
        let dir = tempfile::tempdir().expect("temporary test directory");
        let path = dir.path().join("cold-slot.ass");
        let mut doc = DocumentController::new(labelled_script('A'));
        assert!(doc.cold.is_none());

        doc.update_cold_data(|data| data.last_flush_error = Some("pending flush error".into()));
        doc.replace_script_as_import(labelled_script('B'), "import B", "A", None, "B".into())
            .expect("import B");
        assert_eq!(
            doc.take_last_flush_error().as_deref(),
            Some("pending flush error")
        );
        assert!(doc.take_last_flush_error().is_none());
        assert!(
            doc.undo_with_backing_change()
                .expect("undo import")
                .expect("step")
                .1
        );
        assert_eq!(
            doc.script().events().next().expect("A").text(),
            "A".repeat(4096)
        );
        assert!(
            doc.redo_with_backing_change()
                .expect("redo import")
                .expect("step")
                .1
        );
        assert_eq!(
            doc.script().events().next().expect("B").text(),
            "B".repeat(4096)
        );

        doc.save_as(&path).expect("save imported script");
        doc.update_cold_data(|data| data.last_flush_error = Some("older flush error".into()));
        doc.reload_from_disk().expect("reload imported script");
        assert!(doc.cold.is_none());
        assert_eq!(doc.undo_len(), 0);
        assert!(doc.take_last_flush_error().is_none());
        assert_eq!(
            doc.script().events().next().expect("B").text(),
            "B".repeat(4096)
        );
    }

    #[test]
    fn sparse_backing_survives_eviction_but_not_redo_reuse() {
        let mut doc = DocumentController::new(labelled_script('A'));
        doc.replace_script_as_import(labelled_script('B'), "import B", "A", None, "B".into())
            .expect("import B");
        doc.replace_script_as_import(labelled_script('C'), "import C", "B", None, "C".into())
            .expect("import C");
        doc.set_undo_budget(1024, 1);
        assert_eq!(doc.undo_len(), 1);
        assert_eq!(
            doc.script_backings()
                .expect("import backing store")
                .entries
                .len(),
            1
        );
        assert!(
            doc.undo_with_backing_change()
                .expect("undo C")
                .expect("step")
                .1
        );
        assert_eq!(doc.imported_script_identity(), Some(("B", None)));
        assert!(
            doc.redo_with_backing_change()
                .expect("redo C")
                .expect("step")
                .1
        );
        assert_eq!(doc.imported_script_identity(), Some(("C", None)));
        assert!(
            doc.undo_with_backing_change()
                .expect("undo C again")
                .expect("step")
                .1
        );
        doc.commit(
            "ordinary edit",
            EditCommand::ModifyEventText {
                index: 0,
                before: "B".repeat(4096),
                after: "ordinary".to_owned(),
            },
            CommitType::TEXT,
        )
        .expect("branch history");
        assert!(
            doc.script_backings()
                .expect("import map")
                .entries
                .is_empty()
        );
        assert!(
            !doc.undo_with_backing_change()
                .expect("undo text")
                .expect("step")
                .1
        );
        assert_eq!(doc.imported_script_identity(), Some(("B", None)));
        doc.replace_script_as_import(labelled_script('D'), "import D", "B", None, "D".into())
            .expect("import D");
        assert!(
            doc.undo_with_backing_change()
                .expect("undo D")
                .expect("step")
                .1
        );
        assert_eq!(doc.imported_script_identity(), Some(("B", None)));
    }

    #[test]
    fn active_amend_before_import_undo_or_redo_settles_amend_first() {
        let mut doc = DocumentController::new(labelled_script('A'));
        doc.replace_script_as_import(labelled_script('B'), "import B", "A", None, "B".into())
            .expect("import B");
        assert_eq!(doc.desc_cursor, 1);

        // An active amend on the imported script must flush into its own text step first,
        // so the first Ctrl+Z undoes only the typed text and leaves the imported script active.
        doc.amend_text(0, "typing after import", "typed on B")
            .expect("start amend on imported script");
        assert_eq!(doc.desc_cursor, 1);
        let (desc, changed) = doc
            .undo_with_backing_change()
            .expect("undo settled amend")
            .expect("step");
        assert_eq!(desc, "typing after import");
        assert!(!changed);
        assert_eq!(doc.imported_script_identity(), Some(("B", None)));
        assert_eq!(
            doc.script().events().next().expect("B").text(),
            "B".repeat(4096)
        );
        assert_eq!(
            (doc.desc_cursor, doc.undo.undo_len(), doc.undo.redo_len()),
            (1, 1, 1)
        );

        // A no-op amend settles without pushing a step, so undo crosses the import step.
        doc.amend_text(0, "noop amend", &"B".repeat(4096))
            .expect("start no-op amend");
        let (desc, changed) = doc
            .undo_with_backing_change()
            .expect("undo import after no-op amend")
            .expect("step");
        assert_eq!(desc, "import B");
        assert!(changed);
        assert_eq!(doc.imported_script_identity(), Some(("A", None)));
        assert_eq!(
            doc.script().events().next().expect("A").text(),
            "A".repeat(4096)
        );
        assert_eq!(
            (doc.desc_cursor, doc.undo.undo_len(), doc.undo.redo_len()),
            (0, 0, 2)
        );

        // Typing while undone before an import step settles and truncates the redo import branch.
        doc.amend_text(0, "typing while undone", "branched A")
            .expect("amend before redo");
        assert!(
            doc.redo_with_backing_change()
                .expect("redo after amend settles")
                .is_none()
        );
        assert_eq!(doc.imported_script_identity(), Some(("A", None)));
        assert!(
            doc.script_backings()
                .expect("import map")
                .entries
                .is_empty()
        );
        let (desc, changed) = doc
            .undo_with_backing_change()
            .expect("undo branched text")
            .expect("step");
        assert_eq!(desc, "typing while undone");
        assert!(!changed);
        assert_eq!(
            doc.script().events().next().expect("A").text(),
            "A".repeat(4096)
        );
    }
}
