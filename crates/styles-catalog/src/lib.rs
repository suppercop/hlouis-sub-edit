//! Aegisub 3.5.1 `.sty` style catalog storage, style import with conflict resolution,
//! atomic style rename + `\r` propagation, and unused/missing style diagnostics.
//!
//! Mirrors Aegisub `src/ass_style_storage.cpp` and `src/dialog_style_manager.cpp`.

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use ass_core::{AssStyle, EditCommand, EventEntry, ScriptFile};
use std::borrow::Cow;
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::hash::{BuildHasher, Hasher};
use std::path::Path;
use thiserror::Error;

/// Errors returned by `styles-catalog`.
#[derive(Debug, Error)]
pub enum StylesCatalogError {
    /// Filesystem I/O error reading or writing `.sty` catalog files.
    #[error("catalog I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// Another editor is writing this catalog, or the on-disk version has changed.
    #[error("style catalog changed or is busy; reload the catalog before retrying")]
    Conflict,
    /// Script is missing a `[V4+ Styles]` section.
    #[error("script has no [V4+ Styles] section")]
    MissingStylesSection,
    /// Requested style name does not exist in the script.
    #[error("style not found: {0}")]
    StyleNotFound(String),
    /// Target new style name is empty or already exists in the script.
    #[error("invalid or duplicate target style name: {0}")]
    InvalidTargetName(String),
    /// Style catalog bytes could not be decoded without invalid replacement sequences.
    #[error("catalog encoding `{encoding}` contained invalid byte sequences")]
    DecodingError { encoding: String },
}

/// Strategy when importing or copying a style whose name already exists in the destination.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictPolicy {
    /// Replace the existing style in place.
    Overwrite,
    /// Keep the existing style and rename the incoming style with a numeric suffix
    /// (`Name (1)`, `Name (2)`, ...).
    RenameWithSuffix,
    /// Skip the incoming style and keep the existing one unchanged.
    Skip,
}

/// Fast non-cryptographic FNV-1a hasher for internal style-name maps/sets.
#[derive(Default, Clone, Copy)]
struct FnvBuildHasher;

struct FnvHasher(u64);

impl BuildHasher for FnvBuildHasher {
    type Hasher = FnvHasher;
    #[inline]
    fn build_hasher(&self) -> FnvHasher {
        FnvHasher(0xcbf2_9ce4_8422_2325)
    }
}

impl Hasher for FnvHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let mut h = self.0;
        for &b in bytes {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
        self.0 = h;
    }
    #[inline]
    fn write_u8(&mut self, i: u8) {
        self.0 ^= u64::from(i);
        self.0 = self.0.wrapping_mul(0x0100_0000_01b3);
    }
}

/// Strips leading `*` markers (Aegisub/libass convention) with a fast-path check.
#[inline]
fn strip_star(s: &str) -> &str {
    if s.as_bytes().first() == Some(&b'*') {
        s.trim_start_matches('*')
    } else {
        s
    }
}

#[inline]
fn strip_star_bytes(mut b: &[u8]) -> &[u8] {
    while let Some((&b'*', rest)) = b.split_first() {
        b = rest;
    }
    b
}

/// Zero-validation byte-slice key for case-insensitive, `*`-stripped style-name sets.
#[derive(Clone, Copy)]
struct StyleBytesKey<'a>(&'a [u8]);

impl<'a> StyleBytesKey<'a> {
    #[inline]
    fn new(bytes: &'a [u8]) -> Self {
        Self(strip_star_bytes(bytes))
    }
}

impl PartialEq for StyleBytesKey<'_> {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.0.len() == other.0.len() && self.0.eq_ignore_ascii_case(other.0)
    }
}

impl Eq for StyleBytesKey<'_> {}

impl std::hash::Hash for StyleBytesKey<'_> {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        for &b in self.0 {
            state.write_u8(b.to_ascii_lowercase());
        }
    }
}

/// Case-insensitive, `*`-stripped borrowed/owned key for style name lookup.
#[derive(Clone)]
struct StyleKey<'a>(Cow<'a, str>);

impl<'a> StyleKey<'a> {
    #[inline]
    fn borrowed(name: &'a str) -> Self {
        Self(Cow::Borrowed(strip_star(name)))
    }
    #[inline]
    fn owned(name: String) -> Self {
        Self(Cow::Owned(name))
    }
}

impl PartialEq for StyleKey<'_> {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        strip_star(&self.0).eq_ignore_ascii_case(strip_star(&other.0))
    }
}

impl Eq for StyleKey<'_> {}

impl std::hash::Hash for StyleKey<'_> {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        for b in strip_star(&self.0).bytes() {
            state.write_u8(b.to_ascii_lowercase());
        }
    }
}

/// An in-memory Aegisub style catalog (corresponds to one `<name>.sty` file).
#[derive(Debug, Clone)]
pub struct StyleCatalog {
    /// Logical catalog name (filename stem without `.sty`).
    pub name: String,
    /// Ordered list of styles in this catalog.
    pub styles: Vec<AssStyle>,
}

/// Drops any cached verbatim source `Style:` line from `style` so future serialization uses the
/// destination `[V4+ Styles]` section's `Format:` column order.
#[inline]
#[must_use]
pub fn normalize_style_schema(mut style: AssStyle) -> AssStyle {
    if style.has_cached_raw_line() {
        style.set_bold(style.bold());
    }
    style
}

impl StyleCatalog {
    /// Creates an empty catalog with the given name.
    #[must_use]
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            styles: Vec::new(),
        }
    }

    /// Parses Aegisub `.sty` file text into a [`StyleCatalog`].
    ///
    /// Accepts both full `[V4+ Styles]` sections and bare `Style:` lines (matching Aegisub
    /// `AssStyleStorage::Load`).
    #[must_use]
    pub fn parse_sty(name: impl Into<String>, content: &str) -> Self {
        let body = content.strip_prefix('\u{FEFF}').unwrap_or(content);
        let has_section_header = body.lines().any(|line| {
            let t = line.trim();
            t.eq_ignore_ascii_case("[V4+ Styles]") || t.eq_ignore_ascii_case("[V4 Styles]")
        });
        let parsed = if has_section_header {
            ass_core::parse_ass(body).value
        } else {
            let mut buf = String::with_capacity(body.len() + 256);
            buf.push_str(
                "[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n",
            );
            buf.push_str(body);
            ass_core::parse_ass(&buf).value
        };
        let styles = parsed
            .styles()
            .cloned()
            .map(normalize_style_schema)
            .collect();
        Self {
            name: name.into(),
            styles,
        }
    }

    /// Serializes this catalog to Aegisub `.sty` text format.
    #[must_use]
    pub fn serialize_sty(&self) -> String {
        let mut script = ScriptFile::new_default();
        let sec = script.ensure_styles_section_mut();
        while sec.style_count() > 0 {
            sec.remove_style(0);
        }
        for (i, st) in self.styles.iter().enumerate() {
            sec.insert_style(i, normalize_style_schema(st.clone()));
        }
        script
            .sections
            .retain(|s| matches!(s, ass_core::Section::Styles(_)));
        let mut out = ass_core::serialize_ass(&script);
        if !out.ends_with('\n') {
            out.push('\n');
        }
        out
    }

    /// Copies styles from a [`ScriptFile`] into this catalog under the given [`ConflictPolicy`].
    /// Returns the number of styles added or overwritten.
    pub fn copy_from_script(
        &mut self,
        script: &ScriptFile,
        style_names: Option<&[&str]>,
        policy: ConflictPolicy,
    ) -> usize {
        let filter: Option<HashSet<StyleKey<'_>, FnvBuildHasher>> = style_names.map(|names| {
            let mut set = HashSet::with_capacity_and_hasher(names.len(), FnvBuildHasher);
            for &n in names {
                set.insert(StyleKey::borrowed(n));
            }
            set
        });

        let mut existing: HashMap<StyleKey<'_>, usize, FnvBuildHasher> =
            HashMap::with_capacity_and_hasher(self.styles.len() + 8, FnvBuildHasher);
        for (i, s) in self.styles.iter().enumerate() {
            existing.insert(StyleKey::owned(s.name().to_owned()), i);
        }
        let mut changed = 0usize;

        for st in script.styles() {
            let key = StyleKey::borrowed(st.name());
            if let Some(ref f) = filter
                && !f.contains(&key)
            {
                continue;
            }
            if let Some(&idx) = existing.get(&key) {
                match policy {
                    ConflictPolicy::Overwrite => {
                        self.styles[idx] = normalize_style_schema(st.clone());
                        changed += 1;
                    }
                    ConflictPolicy::RenameWithSuffix => {
                        let new_name = unique_suffix_name(st.name(), |cand| {
                            existing.contains_key(&StyleKey::borrowed(cand))
                        });
                        let mut cloned = st.clone();
                        cloned.set_name(new_name.clone());
                        let new_idx = self.styles.len();
                        self.styles.push(cloned);
                        existing.insert(StyleKey::owned(new_name), new_idx);
                        changed += 1;
                    }
                    ConflictPolicy::Skip => {}
                }
            } else {
                let new_idx = self.styles.len();
                existing.insert(StyleKey::owned(st.name().to_owned()), new_idx);
                self.styles.push(normalize_style_schema(st.clone()));
                changed += 1;
            }
        }
        changed
    }
}

/// Lists all `.sty` catalog names (sorted alphabetically, without extension) in `catalog_dir`.
///
/// # Errors
/// Returns [`StylesCatalogError::Io`] if the directory cannot be read.
pub fn list_catalogs(catalog_dir: &Path) -> Result<Vec<String>, StylesCatalogError> {
    if !catalog_dir.exists() {
        return Ok(Vec::new());
    }
    let mut names = Vec::new();
    for entry in fs::read_dir(catalog_dir)? {
        let entry = entry?;
        if !entry.file_type().is_ok_and(|ft| ft.is_file()) {
            continue;
        }
        let path = entry.path();
        if path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("sty"))
            && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
        {
            names.push(stem.to_owned());
        }
    }
    names.sort();
    Ok(names)
}

fn is_windows_reserved_device_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name);
    let upper = stem.as_bytes();
    matches!(
        upper.len(),
        3 if upper.eq_ignore_ascii_case(b"CON")
            || upper.eq_ignore_ascii_case(b"PRN")
            || upper.eq_ignore_ascii_case(b"AUX")
            || upper.eq_ignore_ascii_case(b"NUL")
    ) || (upper.len() == 4
        && (upper[..3].eq_ignore_ascii_case(b"COM") || upper[..3].eq_ignore_ascii_case(b"LPT"))
        && matches!(upper[3], b'1'..=b'9'))
}

fn validate_catalog_name(name: &str) -> Result<(), StylesCatalogError> {
    if name.trim().is_empty()
        || name == "."
        || name == ".."
        || name.contains("..")
        || name.ends_with('.')
        || name.ends_with(' ')
        || is_windows_reserved_device_name(name.trim())
        || name.chars().any(|c| {
            c.is_control() || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
        })
    {
        return Err(StylesCatalogError::InvalidTargetName(name.to_owned()));
    }
    Ok(())
}

/// Loads `<name>.sty` from `catalog_dir`.
///
/// # Errors
/// Returns [`StylesCatalogError::InvalidTargetName`] if `name` is invalid,
/// [`StylesCatalogError::DecodingError`] if invalid byte sequences were encountered, or
/// [`StylesCatalogError::Io`] if the file cannot be read.
pub fn load_catalog(catalog_dir: &Path, name: &str) -> Result<StyleCatalog, StylesCatalogError> {
    load_catalog_with_revision(catalog_dir, name).map(|(catalog, _)| catalog)
}

/// Exact input of the parser, including BOM, encoding and styles the parser did not retain.
/// Shared between manager snapshots without cloning the file contents.
#[derive(Clone, Debug)]
pub struct CatalogRevision(std::sync::Arc<[u8]>);

/// Reads the catalog and its revision from the same byte buffer.
///
/// # Errors
/// Returns a validation, I/O or decoding error.
pub fn load_catalog_with_revision(
    catalog_dir: &Path,
    name: &str,
) -> Result<(StyleCatalog, CatalogRevision), StylesCatalogError> {
    validate_catalog_name(name)?;
    let path = catalog_dir.join(format!("{name}.sty"));
    let bytes = fs::read(path)?;
    let (text, enc) = ass_core::decode_bytes(&bytes);
    if enc.had_errors {
        return Err(StylesCatalogError::DecodingError {
            encoding: enc.name.to_owned(),
        });
    }
    Ok((
        StyleCatalog::parse_sty(name, &text),
        CatalogRevision(bytes.into()),
    ))
}

/// Explicitly saves or replaces a catalog. Interactive editors use the checked variant.
///
/// # Errors
/// Returns a locking, I/O or name validation error.
pub fn save_catalog(catalog_dir: &Path, catalog: &StyleCatalog) -> Result<(), StylesCatalogError> {
    write_catalog(catalog_dir, catalog, WriteMode::Replace).map(drop)
}

/// Persists an editor change. No baseline means create only; otherwise the file must match
/// the exact bytes previously loaded or saved. Returns the new baseline after publication.
///
/// # Errors
/// Returns a conflict, I/O or name validation error.
pub fn save_catalog_checked(
    dir: &Path,
    catalog: &StyleCatalog,
    expected: Option<&CatalogRevision>,
) -> Result<CatalogRevision, StylesCatalogError> {
    write_catalog(
        dir,
        catalog,
        expected.map_or(WriteMode::Create, WriteMode::Update),
    )
}

#[derive(Clone, Copy)]
enum WriteMode<'a> {
    Create,
    Update(&'a CatalogRevision),
    Replace,
}

fn lock_catalog(dir: &Path, path: &Path) -> Result<autosave::SaveLockGuard, StylesCatalogError> {
    autosave::SaveLockGuard::try_acquire(dir, path)
        .map_err(std::io::Error::other)?
        .ok_or(StylesCatalogError::Conflict)
}

fn verify_current(path: &Path, expected: &CatalogRevision) -> Result<(), StylesCatalogError> {
    match fs::read(path) {
        Ok(bytes) if bytes.as_slice() == expected.0.as_ref() => Ok(()),
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(err.into()),
        _ => Err(StylesCatalogError::Conflict),
    }
}

/// Removes a known catalog only while its current revision still matches.
///
/// # Errors
/// Returns a conflict, I/O or name validation error.
pub fn delete_catalog_checked(
    dir: &Path,
    name: &str,
    expected: &CatalogRevision,
) -> Result<(), StylesCatalogError> {
    validate_catalog_name(name)?;
    let path = dir.join(format!("{name}.sty"));
    let _guard = lock_catalog(dir, &path)?;
    verify_current(&path, expected)?;
    fs::remove_file(path)?;
    Ok(())
}

fn write_catalog(
    catalog_dir: &Path,
    catalog: &StyleCatalog,
    mode: WriteMode<'_>,
) -> Result<CatalogRevision, StylesCatalogError> {
    use std::io::Write;
    validate_catalog_name(&catalog.name)?;
    fs::create_dir_all(catalog_dir)?;
    let path = catalog_dir.join(format!("{}.sty", catalog.name));
    let bytes = catalog.serialize_sty().into_bytes();
    // Keep the file name short for 250-byte catalog names. The temporary file owns
    // cleanup only after exclusive creation succeeds; never unlink a colliding file.
    let mut tmp = tempfile::Builder::new()
        .prefix(".sty-")
        .tempfile_in(catalog_dir)?;
    tmp.write_all(&bytes)?;
    tmp.as_file().sync_all()?;
    let tmp = tmp.into_temp_path();
    let _guard = lock_catalog(catalog_dir, &path)?;
    if matches!(mode, WriteMode::Create) {
        // One non-replacing publication, not exists()+rename. On Windows this also
        // lets the filesystem arbitrate case aliases the in-memory list cannot see.
        tmp.persist_noclobber(&path).map_err(|e| e.error)?;
    } else {
        if let WriteMode::Update(expected) = mode {
            verify_current(&path, expected)?;
        }
        // Clear Windows FILE_ATTRIBUTE_TEMPORARY before using the existing replace/retry path.
        let owned = tmp.keep().map_err(|e| e.error)?;
        if let Err(err) = autosave::rename_replacing_with_retry(&owned, &path) {
            // Preserve the publication error even if best-effort cleanup also fails.
            let _ = fs::remove_file(owned);
            return Err(err.into());
        }
    }
    Ok(CatalogRevision(bytes.into()))
}

/// Imports styles from `incoming` (e.g. from a [`StyleCatalog`] or another `.ass` script) into
/// `target` as a single atomic [`EditCommand`], resolving name collisions according to `policy`.
///
/// # Errors
/// Returns [`StylesCatalogError::MissingStylesSection`] if `target` has no `[V4+ Styles]`.
pub fn import_styles(
    target: &ScriptFile,
    incoming: &[AssStyle],
    policy: ConflictPolicy,
) -> Result<EditCommand, StylesCatalogError> {
    let sec = target
        .styles_section()
        .ok_or(StylesCatalogError::MissingStylesSection)?;
    let existing_count = sec.style_count();

    let mut index_by_name: HashMap<StyleKey<'_>, usize, FnvBuildHasher> =
        HashMap::with_capacity_and_hasher(existing_count + incoming.len(), FnvBuildHasher);
    let mut latest_styles: Vec<&AssStyle> = if policy == ConflictPolicy::Overwrite {
        Vec::with_capacity(existing_count + incoming.len())
    } else {
        Vec::new()
    };

    for (i, st) in sec.styles().enumerate() {
        index_by_name.insert(StyleKey::borrowed(st.name()), i);
        if policy == ConflictPolicy::Overwrite {
            latest_styles.push(st);
        }
    }

    let mut next_insert_idx = existing_count;
    let mut cmds = Vec::with_capacity(incoming.len());

    for st in incoming {
        let key = StyleKey::borrowed(st.name());
        match index_by_name.entry(key) {
            Entry::Vacant(vacant) => {
                vacant.insert(next_insert_idx);
                if policy == ConflictPolicy::Overwrite {
                    latest_styles.push(st);
                }
                cmds.push(EditCommand::InsertStyle {
                    index: next_insert_idx,
                    style: Box::new(normalize_style_schema(st.clone())),
                });
                next_insert_idx += 1;
            }
            Entry::Occupied(occupied) => {
                let existing_idx = *occupied.get();
                match policy {
                    ConflictPolicy::Overwrite => {
                        let before = latest_styles
                            .get(existing_idx)
                            .map_or_else(|| st.clone(), |s| (*s).clone());
                        if let Some(slot) = latest_styles.get_mut(existing_idx) {
                            *slot = st;
                        }
                        cmds.push(EditCommand::ModifyStyle {
                            index: existing_idx,
                            before: Box::new(before),
                            after: Box::new(normalize_style_schema(st.clone())),
                        });
                    }
                    ConflictPolicy::RenameWithSuffix => {
                        let new_name = unique_suffix_name(st.name(), |cand| {
                            index_by_name.contains_key(&StyleKey::borrowed(cand))
                        });
                        let mut renamed = st.clone();
                        renamed.set_name(new_name.clone());
                        index_by_name.insert(StyleKey::owned(new_name), next_insert_idx);
                        cmds.push(EditCommand::InsertStyle {
                            index: next_insert_idx,
                            style: Box::new(renamed),
                        });
                        next_insert_idx += 1;
                    }
                    ConflictPolicy::Skip => {}
                }
            }
        }
    }

    Ok(EditCommand::Batch(cmds))
}

/// Imports styles from an external `.ass` file on disk into `target` as one atomic [`EditCommand`].
///
/// # Errors
/// Returns [`StylesCatalogError`] on I/O failure or if `target` has no `[V4+ Styles]`.
pub fn import_styles_from_ass_file(
    target: &ScriptFile,
    ass_path: &Path,
    policy: ConflictPolicy,
) -> Result<EditCommand, StylesCatalogError> {
    let bytes = fs::read(ass_path)?;
    let source = ass_core::parse_ass_bytes(&bytes).0.value;
    let styles: Vec<AssStyle> = source.styles().cloned().collect();
    import_styles(target, &styles, policy)
}

#[inline(never)]
fn push_renamed_event(
    cmds: &mut Vec<EditCommand>,
    idx: usize,
    ev: &ass_core::AssEvent,
    new_style: Option<&str>,
    replaced_text: Option<String>,
) {
    let before = ev.clone();
    let after = ev.clone_with_edits(new_style, replaced_text);
    cmds.push(EditCommand::ModifyEvent {
        index: idx,
        before: Box::new(before),
        after: Box::new(after),
    });
}

/// Appends [`EditCommand::ModifyEvent`] commands to `cmds` for every event in `script` whose
/// `Style` field or `\rOldName` override tag references `old_name`, replacing it with `new_name`.
pub fn propagate_style_rename_events(
    script: &ScriptFile,
    old_name: &str,
    new_name: &str,
    cmds: &mut Vec<EditCommand>,
) {
    let old_trimmed = strip_star(old_name);
    let Some(ev_sec) = script.events_section() else {
        return;
    };
    let est = (ev_sec.event_count() / 16).min(1024);
    if cmds.capacity() < cmds.len() + est {
        cmds.reserve(est);
    }
    let mut idx = 0usize;
    for entry in ev_sec.entries() {
        let EventEntry::Event(ev) = entry else {
            continue;
        };
        let style_matches = ev.style_matches_ignore_ascii_case(old_trimmed);
        let replaced_text = replace_r_tag_style(ev.text(), old_trimmed, new_name);
        if style_matches || replaced_text.is_some() {
            push_renamed_event(
                cmds,
                idx,
                ev,
                style_matches.then_some(new_name),
                replaced_text,
            );
        }
        idx += 1;
    }
}

/// Renames `old_name` to `new_name` in `[V4+ Styles]` and, when `propagate_to_events` is `true`,
/// updates every event's `Style` field AND every `\rOldName` override tag in `[Events]`, all as
/// ONE atomic [`EditCommand::Batch`].
///
/// Mirrors Aegisub `src/dialog_style_editor.cpp` ("Update all lines using this style?").
///
/// # Errors
/// Returns [`StylesCatalogError`] if `[V4+ Styles]` is missing, `old_name` is not found, or
/// `new_name` is empty / already exists.
pub fn rename_style(
    script: &ScriptFile,
    old_name: &str,
    new_name: &str,
    propagate_to_events: bool,
) -> Result<EditCommand, StylesCatalogError> {
    let new_trimmed = strip_star(new_name);
    if new_name.trim().is_empty()
        || new_trimmed.trim().is_empty()
        || new_name
            .chars()
            .any(|c| matches!(c, ',' | '\r' | '\n' | '\\' | '}' | '\0'))
    {
        return Err(StylesCatalogError::InvalidTargetName(new_name.to_owned()));
    }
    let old_trimmed = strip_star(old_name);
    let styles_sec = script
        .styles_section()
        .ok_or(StylesCatalogError::MissingStylesSection)?;

    let mut target: Option<(usize, &AssStyle)> = None;
    for (i, st) in styles_sec.styles().enumerate() {
        let st_trimmed = strip_star(st.name());
        if st_trimmed.eq_ignore_ascii_case(old_trimmed) && target.is_none() {
            target = Some((i, st));
        } else if st_trimmed.eq_ignore_ascii_case(new_trimmed) {
            return Err(StylesCatalogError::InvalidTargetName(new_name.to_owned()));
        }
    }
    let (style_idx, target_style) =
        target.ok_or_else(|| StylesCatalogError::StyleNotFound(old_name.to_owned()))?;
    if target_style.name() == new_name {
        return Ok(EditCommand::Batch(Vec::new()));
    }

    let mut cmds = Vec::with_capacity(if propagate_to_events { 1024 } else { 1 });
    let before_style = target_style.clone();
    let mut after_style = before_style.clone();
    after_style.set_name(new_name);
    cmds.push(EditCommand::ModifyStyle {
        index: style_idx,
        before: Box::new(before_style),
        after: Box::new(after_style),
    });

    if propagate_to_events {
        propagate_style_rename_events(script, old_name, new_name, &mut cmds);
    }

    Ok(EditCommand::Batch(cmds))
}

/// Returns `true` if `text` contains any `\r<style>` override tag matching `target_name`
/// (case-insensitive, ignoring leading `*`).
#[must_use]
pub fn event_text_uses_r_style(text: &str, target_name: &str) -> bool {
    let target_trimmed = strip_star(target_name);
    let mut found = false;
    visit_r_tag_spans(text, |start, end| {
        if strip_star(&text[start..end]).eq_ignore_ascii_case(target_trimmed) {
            found = true;
            return false;
        }
        true
    });
    found
}

/// Returns the names of all styles defined in `[V4+ Styles]` that are not referenced by any
/// event's `Style` field or `\rStyleName` override tag.
#[must_use]
pub fn find_unused_styles(script: &ScriptFile) -> Vec<String> {
    let Some(styles_sec) = script.styles_section() else {
        return Vec::new();
    };
    let style_count = styles_sec.style_count();
    if style_count == 0 {
        return Vec::new();
    }

    // Track the shrinking set of still-unreferenced defined styles so we can exit early as soon
    // as every defined style has been seen, and never grow the set on unknown event styles.
    let mut remaining: HashSet<StyleBytesKey<'_>, FnvBuildHasher> =
        HashSet::with_capacity_and_hasher(style_count, FnvBuildHasher);
    for st in styles_sec.styles() {
        remaining.insert(StyleBytesKey::new(st.name().as_bytes()));
    }

    let mut last_style: Option<&[u8]> = None;
    for ev in script.events() {
        let style_bytes = ev.style_bytes();
        if last_style != Some(style_bytes) {
            last_style = Some(style_bytes);
            remaining.remove(&StyleBytesKey::new(style_bytes));
            if remaining.is_empty() {
                return Vec::new();
            }
        }
        visit_r_tag_spans(ev.text(), |start, end| {
            remaining.remove(&StyleBytesKey::new(&ev.text().as_bytes()[start..end]));
            !remaining.is_empty()
        });
        if remaining.is_empty() {
            return Vec::new();
        }
    }

    styles_sec
        .styles()
        .filter(|st| remaining.contains(&StyleBytesKey::new(st.name().as_bytes())))
        .map(|st| st.name().to_owned())
        .collect()
}

/// Returns `(event_index, missing_style_name)` for every event whose `Style` field or `\rStyle`
/// override references a style not present in `[V4+ Styles]`. Duplicate missing references within
/// the same event are deduplicated.
#[must_use]
pub fn find_missing_style_events(script: &ScriptFile) -> Vec<(usize, String)> {
    let mut defined: HashSet<StyleBytesKey<'_>, FnvBuildHasher> =
        HashSet::with_hasher(FnvBuildHasher);
    for s in script.styles() {
        defined.insert(StyleBytesKey::new(s.name().as_bytes()));
    }
    let mut missing = Vec::new();
    let mut seen_in_event: Vec<&[u8]> = Vec::new();

    for (idx, ev) in script.events().enumerate() {
        seen_in_event.clear();
        let ev_style_bytes = ev.style_bytes();
        if !defined.contains(&StyleBytesKey::new(ev_style_bytes)) {
            missing.push((idx, ev.style().to_owned()));
            seen_in_event.push(strip_star_bytes(ev_style_bytes));
        }
        visit_r_tag_spans(ev.text(), |start, end| {
            let name = &ev.text()[start..end];
            let trimmed = strip_star_bytes(name.as_bytes());
            if !trimmed.is_empty()
                && !defined.contains(&StyleBytesKey::new(trimmed))
                && !seen_in_event
                    .iter()
                    .any(|prev| prev.len() == trimmed.len() && prev.eq_ignore_ascii_case(trimmed))
            {
                missing.push((idx, name.to_owned()));
                seen_in_event.push(trimmed);
            }
            true
        });
    }
    missing
}

fn unique_suffix_name<F>(base: &str, mut exists: F) -> String
where
    F: FnMut(&str) -> bool,
{
    let mut n = 1usize;
    loop {
        let cand = format!("{base} ({n})");
        if !exists(&cand) {
            return cand;
        }
        n += 1;
    }
}

/// Fast 8-byte SWAR search for a single ASCII byte (`{` or `}`), returning its offset or `None`.
#[inline]
fn find_byte_swar(bytes: &[u8], needle: u8, mask: u64) -> Option<usize> {
    let (chunks, remainder) = bytes.as_chunks::<8>();
    let mut offset = 0usize;
    for chunk in chunks {
        let w = u64::from_ne_bytes(*chunk) ^ mask;
        let hit = w.wrapping_sub(0x0101_0101_0101_0101) & !w & 0x8080_8080_8080_8080;
        if hit != 0 {
            #[cfg(target_endian = "little")]
            let lane = (hit.trailing_zeros() >> 3) as usize;
            #[cfg(target_endian = "big")]
            let lane = (hit.leading_zeros() >> 3) as usize;
            return Some(offset + lane);
        }
        offset += 8;
    }
    for (i, &b) in remainder.iter().enumerate() {
        if b == needle {
            return Some(offset + i);
        }
    }
    None
}

/// Returns `true` if `bytes[after_r..block_end]` starts a `VSFilterMod` `\rnd` / `\rndx` / `\rndy`
/// / `\rndz` / `\rnds` override tag rather than a `\r<style>` reset tag.
#[inline]
fn is_rnd_tag(bytes: &[u8], after_r: usize, block_end: usize, in_t: bool) -> bool {
    let rest = &bytes[after_r..block_end];
    if !rest.starts_with(b"nd") {
        return false;
    }
    let mut idx = 2usize;
    if idx < rest.len() && matches!(rest[idx], b'x' | b'y' | b'z' | b's') {
        idx += 1;
    }
    match rest.get(idx).copied() {
        None | Some(b'\\' | b'+' | b'-' | b'.') => true,
        Some(b')') => in_t,
        Some(b) => b.is_ascii_digit() || b.is_ascii_whitespace(),
    }
}

/// Visits every non-empty `\r<style>` name span `(name_start, name_end)` inside `{...}` blocks
/// starting from `first_open` (which must point to a `{` byte).
///
/// Tracks `\t(...)` parenthesis nesting depth (including nested `(` from tags like `\clip(...)`
/// and balanced parentheses inside style names like `{\t(\rDefault (1))}`) so the closing `)` of
/// `\t(...)` terminates `\r<name>`, while allowing parentheses inside style names outside `\t`
/// (e.g. `{\rDefault (1)}`). Skips `\rnd` / `\rnd[xyzs]` override tags so `\rnd5` is never
/// misread as `\r` with style `"nd5"`. Returning `false` from `visit` stops scanning early.
#[inline]
fn visit_r_tag_spans_from<F>(text: &str, first_open: usize, mut visit: F)
where
    F: FnMut(usize, usize) -> bool,
{
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut pos = first_open;

    while pos < len {
        let Some(rel_open) = find_byte_swar(&bytes[pos..], b'{', 0x7B7B_7B7B_7B7B_7B7B) else {
            return;
        };
        let block_start = pos + rel_open + 1;
        let Some(rel_close) = find_byte_swar(&bytes[block_start..], b'}', 0x7D7D_7D7D_7D7D_7D7D)
        else {
            return;
        };
        let block_end = block_start + rel_close;

        let mut i = block_start;
        let mut t_depth = 0u32;
        while i < block_end {
            let b = bytes[i];
            if b == b'\\' {
                if i + 1 < block_end {
                    let next = bytes[i + 1];
                    if next == b'r' {
                        let name_start = i + 2;
                        if is_rnd_tag(bytes, name_start, block_end, t_depth > 0) {
                            i = name_start + 2;
                            continue;
                        }
                        let mut name_end = name_start;
                        let mut inner_parens = 0u32;
                        while name_end < block_end {
                            let nb = bytes[name_end];
                            if nb == b'\\' {
                                break;
                            }
                            if t_depth > 0 {
                                if nb == b'(' {
                                    inner_parens = inner_parens.saturating_add(1);
                                } else if nb == b')' {
                                    if inner_parens == 0 {
                                        break;
                                    }
                                    inner_parens -= 1;
                                }
                            }
                            name_end += 1;
                        }
                        if name_end > name_start && !visit(name_start, name_end) {
                            return;
                        }
                        i = name_end;
                        continue;
                    } else if next == b't' {
                        let mut j = i + 2;
                        while j < block_end && bytes[j].is_ascii_whitespace() {
                            j += 1;
                        }
                        if j < block_end && bytes[j] == b'(' {
                            t_depth = t_depth.saturating_add(1);
                            i = j + 1;
                            continue;
                        }
                    }
                }
                i += 1;
            } else if b == b'(' && t_depth > 0 {
                t_depth = t_depth.saturating_add(1);
                i += 1;
            } else if b == b')' && t_depth > 0 {
                t_depth -= 1;
                i += 1;
            } else {
                i += 1;
            }
        }
        pos = block_end + 1;
    }
}

#[inline]
fn visit_r_tag_spans<F>(text: &str, visit: F)
where
    F: FnMut(usize, usize) -> bool,
{
    let Some(first_open) = find_byte_swar(text.as_bytes(), b'{', 0x7B7B_7B7B_7B7B_7B7B) else {
        return;
    };
    visit_r_tag_spans_from(text, first_open, visit);
}

/// Zero-allocation fast path: returns `None` when `text` contains no `\r<old_name>` inside `{...}`.
/// Only allocates a new `String` when at least one `\r<old_name>` is actually replaced.
#[inline]
fn replace_r_tag_style(text: &str, old_trimmed: &str, new_name: &str) -> Option<String> {
    let first_open = find_byte_swar(text.as_bytes(), b'{', 0x7B7B_7B7B_7B7B_7B7B)?;
    replace_r_tag_style_slow(text, first_open, old_trimmed, new_name)
}

#[inline(never)]
fn replace_r_tag_style_slow(
    text: &str,
    first_open: usize,
    old_trimmed: &str,
    new_name: &str,
) -> Option<String> {
    let mut out: Option<String> = None;
    let mut last_copied = 0usize;

    visit_r_tag_spans_from(text, first_open, |name_start, name_end| {
        if strip_star(&text[name_start..name_end]).eq_ignore_ascii_case(old_trimmed) {
            let extra = new_name.len().saturating_sub(old_trimmed.len());
            let buf = out.get_or_insert_with(|| String::with_capacity(text.len() + extra));
            buf.push_str(&text[last_copied..name_start]);
            buf.push_str(new_name);
            last_copied = name_end;
        }
        true
    });

    if let Some(mut buf) = out {
        buf.push_str(&text[last_copied..]);
        Some(buf)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn sample_script() -> ScriptFile {
        let raw = "\
[Script Info]
ScriptType: v4.00+

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1
Style: Sign,Arial,36,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,8,10,10,10,1
Style: UnusedStyle,Arial,36,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,8,10,10,10,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,,Hello {\\rSign\\b1}world{\\rDefault}
Dialogue: 0,0:00:04.00,0:00:06.00,GhostStyle,,0,0,0,,Missing style here
";
        ass_core::parse_ass(raw).value
    }

    #[test]
    fn locked_catalog_must_not_be_changed_and_deleted_catalog_must_not_be_revived() {
        let dir = tempdir().expect("tmp");
        let path = dir.path().join("Shared.sty");
        let mut cat = StyleCatalog::new("Shared");
        let revision = save_catalog_checked(dir.path(), &cat, None).expect("create");
        let original = fs::read(&path).expect("read original");
        let guard = lock_catalog(dir.path(), &path).expect("other editor");
        cat.styles.push(AssStyle::default());
        assert!(matches!(
            save_catalog_checked(dir.path(), &cat, Some(&revision)),
            Err(StylesCatalogError::Conflict)
        ));
        assert!(matches!(
            delete_catalog_checked(dir.path(), &cat.name, &revision),
            Err(StylesCatalogError::Conflict)
        ));
        assert_eq!(fs::read(&path).expect("not modified"), original);
        drop(guard);
        delete_catalog_checked(dir.path(), &cat.name, &revision).expect("delete");
        assert!(matches!(
            save_catalog_checked(dir.path(), &cat, Some(&revision)),
            Err(StylesCatalogError::Conflict)
        ));
        assert!(!path.exists());
        assert!(
            !fs::read_dir(dir.path())
                .expect("dir")
                .flatten()
                .any(|e| e.file_name().to_string_lossy().starts_with(".sty-"))
        );
    }

    #[test]
    fn catalog_roundtrip_and_import_conflicts() {
        let dir = tempdir().expect("tmp");
        let mut script = sample_script();

        let mut cat = StyleCatalog::new("DefaultCatalog");
        let copied = cat.copy_from_script(&script, None, ConflictPolicy::Overwrite);
        assert_eq!(copied, 3);
        save_catalog(dir.path(), &cat).expect("save");
        assert_eq!(
            list_catalogs(dir.path()).expect("list"),
            vec!["DefaultCatalog"]
        );

        let loaded = load_catalog(dir.path(), "DefaultCatalog").expect("load");
        assert_eq!(loaded.styles.len(), 3);

        // Import with RenameWithSuffix creates "Default (1)", "Sign (1)", "UnusedStyle (1)"
        let cmd = import_styles(&script, &loaded.styles, ConflictPolicy::RenameWithSuffix)
            .expect("import");
        cmd.apply(&mut script).expect("apply");
        assert_eq!(script.styles().count(), 6);
        assert!(script.styles().any(|s| s.name() == "Default (1)"));
    }

    #[test]
    fn rename_propagates_to_style_and_r_tags_and_diagnostics_work() {
        let mut script = sample_script();
        assert_eq!(find_unused_styles(&script), vec!["UnusedStyle"]);
        assert_eq!(
            find_missing_style_events(&script),
            vec![(1, "GhostStyle".to_owned())]
        );

        let cmd = rename_style(&script, "Sign", "SignTop", true).expect("rename");
        cmd.apply(&mut script).expect("apply");

        assert!(script.styles().any(|s| s.name() == "SignTop"));
        assert!(!script.styles().any(|s| s.name() == "Sign"));
        let ev0 = script.events().next().expect("ev0");
        assert_eq!(ev0.text(), r"Hello {\rSignTop\b1}world{\rDefault}");
    }

    #[test]
    fn r_tag_handles_parenthesized_style_names_and_t_blocks() {
        let raw = "\
[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default (1),Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1
Style: Sign,Arial,36,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,8,10,10,10,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:01.00,0:00:03.00,Sign,,0,0,0,,{\\rDefault (1)}A{\\t(\\rSign)}B
";
        let mut script = ass_core::parse_ass(raw).value;
        assert_eq!(find_unused_styles(&script), Vec::<String>::new());
        assert!(event_text_uses_r_style(
            script.events().next().expect("ev").text(),
            "Default (1)"
        ));

        let cmd = rename_style(&script, "Default (1)", "MainStyle", true).expect("rename");
        cmd.apply(&mut script).expect("apply");
        assert_eq!(
            script.events().next().expect("ev").text(),
            r"{\rMainStyle}A{\t(\rSign)}B"
        );
    }

    #[test]
    fn r_tag_nested_parens_in_t_and_rnd_tags_regression() {
        let raw = "\
[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1
Style: Default (1),Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1
Style: Sign,Arial,36,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,8,10,10,10,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,,{\\t(0,500,\\clip(0,0,100,100)\\rSign)}A{\\t(\\clip(0,0,10,10)\\rDefault (1))}B
Dialogue: 0,0:00:04.00,0:00:06.00,Default,,0,0,0,,{\\rnd5\\rnd-2.5\\rndx10\\rndy3\\rndz1\\rnds2\\rnd}C
";
        let mut script = ass_core::parse_ass(raw).value;
        assert_eq!(find_unused_styles(&script), Vec::<String>::new());
        assert_eq!(find_missing_style_events(&script), Vec::new());

        assert!(!event_text_uses_r_style(r"{\rnd5}", "nd5"));
        assert!(!event_text_uses_r_style(r"{\rndx10}", "ndx10"));
        assert!(!event_text_uses_r_style(r"{\t(\rnd5)}", "nd5"));
        assert!(event_text_uses_r_style(
            r"{\t(\clip(0,0,100,100)\rSign)}",
            "Sign"
        ));
        assert!(event_text_uses_r_style(
            r"{\t(\clip(0,0,10,10)\rDefault (1))}",
            "Default (1)"
        ));

        let cmd = rename_style(&script, "Sign", "SignNew", true).expect("rename Sign");
        cmd.apply(&mut script).expect("apply Sign");
        assert_eq!(
            script.events().next().expect("ev0").text(),
            r"{\t(0,500,\clip(0,0,100,100)\rSignNew)}A{\t(\clip(0,0,10,10)\rDefault (1))}B"
        );

        let cmd2 = rename_style(&script, "Default (1)", "MainOne", true).expect("rename Default1");
        cmd2.apply(&mut script).expect("apply Default1");
        assert_eq!(
            script.events().next().expect("ev0").text(),
            r"{\t(0,500,\clip(0,0,100,100)\rSignNew)}A{\t(\clip(0,0,10,10)\rMainOne)}B"
        );
    }

    #[test]
    fn catalog_name_validation_and_missing_style_dedup() {
        let dir = tempdir().expect("tmp");
        for bad in [
            "",
            ".",
            "..",
            "a:b",
            "a*b",
            "foo.",
            "bad\nname",
            "bad\tname",
        ] {
            assert!(
                load_catalog(dir.path(), bad).is_err(),
                "expected err for {bad:?}"
            );
        }
        let raw = "\
[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:01.00,0:00:03.00,Ghost,,0,0,0,,{\\rGhost}a{\\rghost}b
";
        let script = ass_core::parse_ass(raw).value;
        assert_eq!(
            find_missing_style_events(&script),
            vec![(0, "Ghost".to_owned())]
        );
        assert!(rename_style(&script, "Default", "***", true).is_err());
    }

    #[test]
    fn find_byte_swar_matches_linear_position() {
        let samples = [
            "",
            "{",
            "}",
            "abcdefg",
            "abcdefgh",
            "Tiếng Việt không có ngoặc nhọn ở đây",
            "Tiếng Việt {\\rSign} kết thúc",
            "01234567{89abcdef}",
            "0123456789abcdef{",
        ];
        for s in samples {
            let b = s.as_bytes();
            assert_eq!(
                find_byte_swar(b, b'{', 0x7B7B_7B7B_7B7B_7B7B),
                b.iter().position(|&c| c == b'{'),
                "mismatch for '{{' in {s:?}"
            );
            assert_eq!(
                find_byte_swar(b, b'}', 0x7D7D_7D7D_7D7D_7D7D),
                b.iter().position(|&c| c == b'}'),
                "mismatch for '}}' in {s:?}"
            );
        }
        for len in 0..=24 {
            for hit in 0..=len {
                let mut buf = vec![b'a'; len];
                if hit < len {
                    buf[hit] = b'{';
                }
                assert_eq!(
                    find_byte_swar(&buf, b'{', 0x7B7B_7B7B_7B7B_7B7B),
                    buf.iter().position(|&c| c == b'{')
                );
            }
        }
    }

    #[test]
    fn find_unused_styles_equivalence_and_edge_cases() {
        // Empty script (no styles, no events)
        let empty = ass_core::parse_ass("[Script Info]\nScriptType: v4.00+\n").value;
        assert_eq!(find_unused_styles(&empty), Vec::<String>::new());

        // Styles with no events -> all unused in declaration order
        let no_events = "\
[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Alpha,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1
Style: Tiếng Việt,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1
";
        let script_no_ev = ass_core::parse_ass(no_events).value;
        assert_eq!(
            find_unused_styles(&script_no_ev),
            vec!["Alpha".to_owned(), "Tiếng Việt".to_owned()]
        );

        // Mix of repeated styles, * prefix, case-insensitivity, \r usage, unknown styles, and one unused style
        let mixed = "\
[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1
Style: *Sign,Arial,36,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,8,10,10,10,1
Style: Tiếng Việt,Arial,36,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,8,10,10,10,1
Style: Orphan,Arial,36,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,8,10,10,10,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:01.00,0:00:02.00,default,,0,0,0,,Line 1
Dialogue: 0,0:00:02.00,0:00:03.00,default,,0,0,0,,Line 2
Dialogue: 0,0:00:03.00,0:00:04.00,Ghost,,0,0,0,,{\\rSIGN}Line 3
Dialogue: 0,0:00:04.00,0:00:05.00,default,,0,0,0,,{\\t(\\clip(0,0,1,1)\\rTiếng Việt)}Line 4
";
        let script_mixed = ass_core::parse_ass(mixed).value;
        assert_eq!(find_unused_styles(&script_mixed), vec!["Orphan".to_owned()]);
    }

    #[test]
    fn load_catalog_surfaces_decoding_errors_instead_of_swallowing_replacement_chars() {
        let dir = tempfile::tempdir().expect("tempdir");
        // UTF-8 BOM followed by invalid UTF-8 bytes forces `enc.had_errors == true`.
        let bad_bytes: &[u8] = &[0xEF, 0xBB, 0xBF, b'[', b'V', b'4', 0xFF, 0xFE, b'\n'];
        std::fs::write(dir.path().join("broken.sty"), bad_bytes).expect("write broken");
        let err = load_catalog(dir.path(), "broken").unwrap_err();
        assert!(
            matches!(err, StylesCatalogError::DecodingError { .. }),
            "{err:?}"
        );
    }

    #[test]
    fn ass_04_reordered_and_reduced_styles_preserve_fields_across_catalog_and_import() {
        let source_raw = "\
[Script Info]
ScriptType: v4.00+

[V4+ Styles]
Format: Fontname, Fontsize, Name, PrimaryColour, Bold
Style: Comic Sans MS,72,Sign,&H0000FFFF,-1
";
        let source = ass_core::parse_ass(source_raw).value;

        // 1. Copy reordered/reduced style into StyleCatalog, serialize `.sty`, and reload.
        let mut cat = StyleCatalog::new("Reordered");
        let copied_count = cat.copy_from_script(&source, None, ConflictPolicy::Overwrite);
        assert_eq!(copied_count, 1);
        let sty = cat.serialize_sty();
        let reloaded = StyleCatalog::parse_sty("Reordered", &sty);
        assert_eq!(reloaded.styles.len(), 1);
        assert_eq!(reloaded.styles[0].name(), "Sign");
        assert_eq!(reloaded.styles[0].fontname(), "Comic Sans MS");
        assert!((reloaded.styles[0].fontsize() - 72.0).abs() < 1e-6);
        assert_eq!(reloaded.styles[0].primary_colour(), "&H0000FFFF");
        assert_eq!(reloaded.styles[0].bold(), -1);

        // 2. Parsing a `.sty` with reordered `[V4+ Styles]` header and re-serializing stays aligned.
        let reordered_sty = "\
[V4+ Styles]
Format: Fontname, Name, Fontsize
Style: Noto Sans,Title,54
";
        let parsed_sty = StyleCatalog::parse_sty("CustomSty", reordered_sty);
        let reserialized = parsed_sty.serialize_sty();
        let reparsed = StyleCatalog::parse_sty("CustomSty", &reserialized);
        assert_eq!(reparsed.styles[0].name(), "Title");
        assert_eq!(reparsed.styles[0].fontname(), "Noto Sans");
        assert!((reparsed.styles[0].fontsize() - 54.0).abs() < 1e-6);

        // 3. Importing a reordered/reduced style into a standard script must serialize under the
        //    destination Format header without swapping columns.
        let mut target = ScriptFile::new_default();
        let incoming: Vec<AssStyle> = source.styles().cloned().collect();
        let cmd = import_styles(&target, &incoming, ConflictPolicy::Overwrite).expect("import");
        cmd.apply(&mut target).expect("apply import");
        let saved_target = ass_core::serialize_ass(&target);
        let reloaded_target = ass_core::parse_ass(&saved_target).value;
        let imported_sign = reloaded_target
            .styles()
            .find(|s| s.name() == "Sign")
            .expect("Sign must retain its Name column after save/reload");
        assert_eq!(imported_sign.fontname(), "Comic Sans MS");
        assert!((imported_sign.fontsize() - 72.0).abs() < 1e-6);
        assert_eq!(imported_sign.primary_colour(), "&H0000FFFF");
        assert_eq!(imported_sign.bold(), -1);

        // 4. Reverse: importing a standard-format style into a reordered target must honor target's
        //    Format header.
        let std_raw = "\
[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: StdStyle,Trebuchet MS,64,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1
";
        let std_styles: Vec<AssStyle> = ass_core::parse_ass(std_raw)
            .value
            .styles()
            .cloned()
            .collect();
        let mut reordered_target = ass_core::parse_ass(source_raw).value;
        let rev_cmd = import_styles(&reordered_target, &std_styles, ConflictPolicy::Overwrite)
            .expect("reverse import");
        rev_cmd.apply(&mut reordered_target).expect("apply reverse");
        let saved_rev = ass_core::serialize_ass(&reordered_target);
        let reparsed_rev = ass_core::parse_ass(&saved_rev).value;
        let rev_style = reparsed_rev
            .styles()
            .find(|s| s.name() == "StdStyle")
            .expect("StdStyle must keep its Name in reordered target");
        assert_eq!(rev_style.fontname(), "Trebuchet MS");
        assert!((rev_style.fontsize() - 64.0).abs() < 1e-6);
    }
}
