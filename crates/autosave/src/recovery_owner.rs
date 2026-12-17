//! [UPGRADE] CORE-12. A directory listing is not permission to discard a snapshot.
//! The session marker, not the document's first live PID, identifies each writer.

use super::{
    AutosaveError, LockOwner, LockStatus, RecoveryCandidate, RecoveryLockIndex, SessionLock,
    classify_io_err, lock_session_guard, parse_lock_owner, policy,
};
use std::borrow::Cow;
use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SnapshotOwner {
    /// This particular editor holds the exact session marker (including its generation).
    Own,
    /// The marker confirms the writer is dead, including a recycled PID.
    Stale,
    /// Legacy or orphan snapshot with no marker or known live writer.
    Unclaimed,
    OtherLive,
    Unknown,
    /// The path does not have an app-generated snapshot identity.
    NotSnapshot,
}

impl SnapshotOwner {
    #[must_use]
    pub const fn may_recover(self) -> bool {
        !matches!(self, Self::OtherLive | Self::NotSnapshot)
    }

    #[must_use]
    pub const fn may_discard(self) -> bool {
        matches!(self, Self::Own | Self::Stale | Self::Unclaimed)
    }
}

#[derive(Clone, Debug)]
pub(super) enum Marker {
    Absent,
    Stale(LockOwner),
    Live(LockOwner),
    Corrupt,
    Unknown,
}

const QUARANTINE_SUFFIX: &str = ".session.lock.corrupt-";

pub(super) fn quarantined_stem(name: &str) -> Option<&str> {
    let (stem, tag) = name.rsplit_once(QUARANTINE_SUFFIX)?;
    (!stem.is_empty() && super::is_instance_tag(tag)).then_some(stem)
}

pub(super) fn stems_eq(a: &str, b: &str) -> bool {
    if cfg!(windows) {
        a.eq_ignore_ascii_case(b)
            || (!a.is_ascii() && !b.is_ascii() && a.to_uppercase() == b.to_uppercase())
    } else {
        a == b
    }
}

/// A membership key, not a substitute for looking up the actual marker path.
pub(super) fn marker_stem_key(stem: &str) -> Cow<'_, str> {
    if cfg!(windows) && (!stem.is_ascii() || stem.bytes().any(|b| b.is_ascii_lowercase())) {
        Cow::Owned(stem.to_uppercase())
    } else {
        Cow::Borrowed(stem)
    }
}

/// Called only while the caller holds the document's stable base guard.
pub(super) fn quarantine_corrupt_marker(dir: &Path, stem: &str) -> Result<PathBuf, AutosaveError> {
    let path = marker_path(dir, stem);
    let meta = fs::symlink_metadata(&path).map_err(|e| classify_io_err(path.clone(), e))?;
    if !meta.is_file() || !matches!(read_marker(&path), Ok(Marker::Corrupt)) {
        // All app writers share the base guard. Re-reading here also avoids
        // moving a marker that became inaccessible or was repaired externally.
        return Err(classify_io_err(
            path,
            io::Error::other("session marker could not be revalidated as corrupt"),
        ));
    }
    // Retain the malformed bytes. The old stem will stay recover-only even if the
    // original marker is absent, so the next writer cannot overwrite or prune its copies.
    let ts = super::timestamp_millis()?;
    let pid = std::process::id();
    loop {
        let seq = super::TEMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dst = dir.join(format!("{stem}{QUARANTINE_SUFFIX}{ts:013}-{pid}-{seq}"));
        if dst
            .try_exists()
            .map_err(|e| classify_io_err(dst.clone(), e))?
        {
            continue;
        }
        fs::rename(&path, &dst).map_err(|e| classify_io_err(path.clone(), e))?;
        return Ok(dst);
    }
}

fn probe(pid: u32, start_time: Option<u64>) -> io::Result<bool> {
    if pid == 0 {
        return Err(io::Error::from(ErrorKind::InvalidData));
    }
    #[cfg(windows)]
    {
        // Only a confirmed dead process or generation mismatch is stale.
        let actual = super::ffi::live_start_time(pid)?;
        Ok(actual.is_some_and(|token| start_time.is_none_or(|start| start == token)))
    }
    #[cfg(not(windows))]
    Ok(super::is_process_alive(pid, start_time))
}

pub(super) fn valid_marker_owner(text: &str) -> Option<LockOwner> {
    let owner = parse_lock_owner(text)?;
    if !text.ends_with('\n')
        || owner.pid == 0
        || text.lines().any(|line| {
            !line.is_empty()
                && !["pid=", "ts=", "start_time="]
                    .iter()
                    .any(|key| line.starts_with(key))
        })
        || text.lines().filter(|line| line.starts_with("pid=")).count() != 1
        || text.lines().filter(|line| line.starts_with("ts=")).count() > 1
        || text
            .lines()
            .filter_map(|line| line.strip_prefix("ts="))
            .any(|ts| ts.trim().parse::<u64>().is_err())
        || text
            .lines()
            .filter(|line| line.starts_with("start_time="))
            .count()
            != usize::from(owner.start_time.is_some())
    {
        return None;
    }
    Some(owner)
}

pub(super) fn read_marker(path: &Path) -> io::Result<Marker> {
    read_marker_with(path, probe)
}

fn read_marker_with(
    path: &Path,
    mut probe_owner: impl FnMut(u32, Option<u64>) -> io::Result<bool>,
) -> io::Result<Marker> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Marker::Absent),
        Err(err) => return Err(err),
    };
    let Some(owner) = std::str::from_utf8(&bytes)
        .ok()
        .and_then(valid_marker_owner)
    else {
        // Only bytes successfully read and rejected by the known format are corrupt.
        return Ok(Marker::Corrupt);
    };
    if probe_owner(owner.pid, owner.start_time)? {
        Ok(Marker::Live(owner))
    } else {
        Ok(Marker::Stale(owner))
    }
}

impl SessionLock {
    pub(super) fn owns_marker(&self, path: &Path, owner: &LockOwner) -> bool {
        let (held_path, held_owner) = match &self.secondary {
            Some((p, o)) => (p, Some(o)),
            None => (&self.lock_path, self.owner.as_ref()),
        };
        held_path == path && held_owner == Some(owner)
    }
}

fn marker_path(dir: &Path, stem: &str) -> PathBuf {
    dir.join(format!("{stem}.session.lock"))
}

impl RecoveryLockIndex {
    pub(super) fn has_quarantined_stem(&self, stem: &str) -> bool {
        self.quarantined.iter().any(|saved| stems_eq(saved, stem))
    }

    fn probe_owner(&mut self, pid: u32, start: Option<u64>) -> io::Result<bool> {
        let key = (pid, start);
        if let Some(result) = self.process_probes.get(&key) {
            return result.map_err(io::Error::from);
        }
        let result = probe(pid, start);
        self.process_probes
            .insert(key, result.as_ref().copied().map_err(io::Error::kind));
        result
    }

    fn marker(&mut self, stem: &str) -> Marker {
        if !self.has_markers && !self.incomplete {
            return Marker::Absent;
        }
        if !self.incomplete
            && let Some(listed) = &self.listed_markers
            && !listed.contains(marker_stem_key(stem).as_ref())
        {
            return Marker::Absent;
        }
        if let Some(marker) = self.markers.get(stem) {
            return marker.clone();
        }
        let path = marker_path(&self.autosave_dir, stem);
        let marker = match read_marker_with(&path, |pid, start| self.probe_owner(pid, start)) {
            Ok(Marker::Corrupt) => {
                self.warnings
                    .push(format!("malformed recovery marker: {}", path.display()));
                Marker::Corrupt
            }
            Ok(marker) => marker,
            Err(err) => {
                self.warnings.push(format!(
                    "unknown recovery owner for {}: {err}",
                    path.display()
                ));
                Marker::Unknown
            }
        };
        self.markers.insert(stem.to_owned(), marker.clone());
        marker
    }

    pub fn may_offer(&mut self, candidate: &RecoveryCandidate, own: Option<&SessionLock>) -> bool {
        candidate
            .path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| self.may_offer_name(name, own))
    }

    /// Read-only offer policy. Without lock markers, only PID-tagged snapshots may belong
    /// to another active process; retain the full classifier for them and partial listings.
    pub fn may_offer_name(&mut self, name: &str, own: Option<&SessionLock>) -> bool {
        let Some(identity) = policy::snapshot_identity(name) else {
            return false;
        };
        (!self.has_markers && !self.incomplete && identity.pid.is_none())
            || self
                .snapshot_owner_identity(name, &identity, own)
                .may_recover()
    }

    /// Classify a single raw stem. A held secondary marker is not ownership of
    /// the primary or another secondary, even within the same process.
    pub fn snapshot_owner(&mut self, name: &str, own: Option<&SessionLock>) -> SnapshotOwner {
        let Some(identity) = policy::snapshot_identity(name) else {
            return SnapshotOwner::NotSnapshot;
        };
        self.snapshot_owner_identity(name, &identity, own)
    }

    fn snapshot_owner_identity(
        &mut self,
        name: &str,
        identity: &policy::SnapshotIdentity<'_>,
        own: Option<&SessionLock>,
    ) -> SnapshotOwner {
        let owner = self.snapshot_owner_parts(name, identity.raw, identity.base, identity.pid, own);
        if identity.recover_only && owner != SnapshotOwner::OtherLive {
            SnapshotOwner::Unknown
        } else {
            owner
        }
    }

    fn snapshot_owner_parts(
        &mut self,
        name: &str,
        raw: &str,
        base: &str,
        pid: Option<u32>,
        own: Option<&SessionLock>,
    ) -> SnapshotOwner {
        let marker = self.marker(raw);
        // Confirmed foreign activity wins over quarantine; a malformed/unreadable
        // marker permits reads only. A quarantine note survives claims and restarts.
        if let Marker::Live(owner) = &marker
            && !own.is_some_and(|s| s.owns_marker(&marker_path(&self.autosave_dir, raw), owner))
        {
            return SnapshotOwner::OtherLive;
        }
        if self.has_quarantined_stem(raw) {
            return SnapshotOwner::Unknown;
        }
        match marker {
            Marker::Live(owner) => {
                return if pid.is_some_and(|pid| pid != owner.pid) {
                    SnapshotOwner::Unknown
                } else {
                    SnapshotOwner::Own
                };
            }
            Marker::Unknown | Marker::Corrupt => return SnapshotOwner::Unknown,
            Marker::Stale(owner) => {
                return if pid.is_some_and(|pid| pid != owner.pid) {
                    SnapshotOwner::Unknown
                } else {
                    SnapshotOwner::Stale
                };
            }
            Marker::Absent => {}
        }
        if let Some(pid) = pid {
            // Untitled files and panic dumps may have a PID but no marker.
            return match self.probe_owner(pid, None) {
                Ok(false) => SnapshotOwner::Unclaimed,
                Ok(true) => SnapshotOwner::OtherLive,
                Err(err) => {
                    self.warnings
                        .push(format!("unknown recovery owner for {name}: {err}"));
                    SnapshotOwner::Unknown
                }
            };
        }
        // CORE-02: a bare legacy stem may be the only surviving copy for
        // an active secondary. A partial directory listing is not proof of absence.
        if self.incomplete {
            return SnapshotOwner::Unknown;
        }
        if !self.secondary.contains_key(base) {
            return SnapshotOwner::Unclaimed;
        }
        match self.status_for_stem(base) {
            LockStatus::Unknown | LockStatus::Corrupt => SnapshotOwner::Unknown,
            LockStatus::Live { .. } => SnapshotOwner::OtherLive,
            LockStatus::Stale => SnapshotOwner::Stale,
            LockStatus::Absent => SnapshotOwner::Unclaimed,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum DiscardOutcome {
    Removed,
    Missing,
    Protected,
}

/// Serialize the fresh ownership check and unlink with `SessionLock::acquire`.
/// Never reuse the dialog's cached marker result across the decision boundary.
pub fn discard_snapshot(
    candidate: &RecoveryCandidate,
    own: Option<&SessionLock>,
) -> Result<DiscardOutcome, AutosaveError> {
    let path = &candidate.path;
    let (Some(dir), Some(name)) = (path.parent(), path.file_name().and_then(|n| n.to_str())) else {
        return Ok(DiscardOutcome::Protected);
    };
    let Some(identity) = policy::snapshot_identity(name) else {
        if path.is_dir() {
            return Err(classify_io_err(
                path.clone(),
                io::Error::from(ErrorKind::IsADirectory),
            ));
        }
        return Ok(DiscardOutcome::Protected);
    };
    if identity.recover_only {
        return Ok(DiscardOutcome::Protected);
    }
    if !dir
        .try_exists()
        .map_err(|e| classify_io_err(dir.to_owned(), e))?
    {
        return Ok(DiscardOutcome::Missing);
    }
    let _guard = lock_session_guard(&marker_path(dir, identity.base))?;
    let mut locks = RecoveryLockIndex::scan(dir)?;
    if !locks.snapshot_owner(name, own).may_discard() {
        return Ok(DiscardOutcome::Protected);
    }
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(DiscardOutcome::Missing),
        Err(e) => return Err(classify_io_err(path.clone(), e)),
    };
    if !meta.is_file()
        || meta
            .modified()
            .map_err(|e| classify_io_err(path.clone(), e))?
            > candidate.modified
    {
        return Ok(DiscardOutcome::Protected);
    }
    match fs::remove_file(path) {
        Ok(()) => Ok(DiscardOutcome::Removed),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(DiscardOutcome::Missing),
        Err(e) => Err(classify_io_err(path.clone(), e)),
    }
}

fn is_in_allowed_dirs(path: &Path, allowed_dirs: &[&Path]) -> bool {
    let Some(parent) = path.parent() else {
        return false;
    };
    let norm_parent = super::canonical_destination(parent);
    allowed_dirs.iter().any(|dir| {
        if dir.as_os_str().is_empty() {
            return false;
        }
        let norm_dir = super::canonical_destination(dir);
        norm_parent == norm_dir || super::same_save_destination(&norm_parent, &norm_dir)
    })
}

/// Discards `candidate` only when its parent directory matches one of `allowed_dirs`
/// (e.g., primary `autosave_dir` or fallback `hlouis-sub-edit-recovery`), preventing accidental
/// unlinking outside owned recovery directories such as bare `%TEMP%`.
pub fn discard_snapshot_in_allowed_dirs(
    candidate: &RecoveryCandidate,
    own: Option<&SessionLock>,
    allowed_dirs: &[&Path],
) -> Result<DiscardOutcome, AutosaveError> {
    if !is_in_allowed_dirs(&candidate.path, allowed_dirs) {
        return Ok(DiscardOutcome::Protected);
    }
    discard_snapshot(candidate, own)
}
