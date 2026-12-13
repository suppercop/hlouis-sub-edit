//! Persistent `BestSource` index cache: entries keyed by schema + `BestSource` version +
//! file size + 5 x 64 KiB content samples (`SipHash-2-4`), in the app cache directory, with a
//! size limit, LRU cleanup, and stale `.tmp` staging-directory sweep.

use crate::bestsource::IndexCache;
use siphasher::sip::SipHasher24;
use std::fs::{self, File};
use std::hash::Hasher as _;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const SAMPLE: u64 = 64 * 1024;
const SUFFIX: &str = ".bsindex";
const TMP_SUFFIX: &str = ".tmp";
const KEY_SCHEMA: &str = "v2";
pub(crate) const STAGING_HELPER_PID: &str = "helper.pid";

/// Default minimum age before an orphaned `.tmp` staging directory is swept.
pub const DEFAULT_TMP_STALE_AGE: Duration = Duration::from_hours(1);

/// Directory of `BestSource` index files with an upper size bound.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexStore {
    dir: PathBuf,
    max_bytes: u64,
}

fn matches_key_entry(file_name: &str, key: &str) -> bool {
    file_name
        .strip_prefix(key)
        .is_some_and(|rest| rest.starts_with('.') && rest.ends_with(SUFFIX))
}

impl IndexStore {
    /// Default limit: 2 GiB (a 24-min 1080p episode needs about 1.5 MB).
    pub const DEFAULT_MAX_BYTES: u64 = 2 * 1024 * 1024 * 1024;

    #[must_use]
    pub fn new(dir: PathBuf, max_bytes: u64) -> Self {
        Self { dir, max_bytes }
    }

    /// `%LOCALAPPDATA%\hlouis-sub-edit\bsindex` (with `%USERPROFILE%\AppData\Local` fallback)
    /// with the default limit.
    #[must_use]
    pub fn default_location() -> Option<Self> {
        let base = user_dirs::var_dir("LOCALAPPDATA").or_else(|| {
            user_dirs::var_dir("USERPROFILE").map(|p| p.join("AppData").join("Local"))
        })?;
        Some(Self::new(
            base.join("hlouis-sub-edit").join("bsindex"),
            Self::DEFAULT_MAX_BYTES,
        ))
    }

    /// Configured maximum cache size in bytes.
    #[must_use]
    pub const fn max_bytes(&self) -> u64 {
        self.max_bytes
    }

    /// Updates the maximum cache size in bytes.
    pub fn set_max_bytes(&mut self, max_bytes: u64) {
        self.max_bytes = max_bytes;
    }

    /// Current total size in bytes of `.bsindex` files in this store.
    pub fn total_bytes(&self) -> io::Result<u64> {
        Ok(self.list()?.iter().map(|(_, len, _)| *len).sum())
    }

    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Stable content key for `video`: incorporates the schema version, `BestSource` version,
    /// file size, and 5 x 64 KiB samples at 0 / 25 / 50 / 75 / 100 %. Does not depend on path
    /// or `mtime`, so moving, copying, or touching a file reuses the verified index.
    pub fn key_for(video: &Path) -> io::Result<String> {
        Self::key_for_with_version(video, crate::BestSourceProvider::version())
    }

    /// Content key for `video` with an explicit `BestSource` version tag (e.g. `2300` for R23).
    pub fn key_for_with_version(video: &Path, bs_version: i32) -> io::Result<String> {
        let mut f = File::open(video)?;
        let size = f.metadata()?.len();
        let mut h = SipHasher24::new_with_keys(0, 0);
        h.write(KEY_SCHEMA.as_bytes());
        h.write(&bs_version.to_le_bytes());
        h.write(&size.to_le_bytes());
        let mut buf = vec![0u8; usize::try_from(SAMPLE).unwrap_or(65_536)];
        let offsets = [
            0,
            size / 4,
            size / 2,
            (size / 4).saturating_mul(3),
            size.saturating_sub(SAMPLE),
        ];
        for off in offsets {
            f.seek(SeekFrom::Start(off))?;
            let n = read_up_to(&mut f, &mut buf)?;
            h.write(&off.to_le_bytes());
            h.write(&(n as u64).to_le_bytes());
            h.write(&buf[..n]);
        }
        Ok(format!(
            "bs{bs_version}-{KEY_SCHEMA}-{:016x}-{size:x}",
            h.finish()
        ))
    }

    /// Removes orphaned `*.tmp` staging directories older than `min_age`.
    ///
    /// Directories younger than `min_age` or owned by a live process are left untouched.
    pub fn sweep_stale_tmp_dirs(&self, min_age: Duration) -> io::Result<usize> {
        let rd = match fs::read_dir(&self.dir) {
            Ok(rd) => rd,
            Err(e) if retry_sweep(&e) => return Ok(0),
            Err(e) => return Err(e),
        };
        let now = SystemTime::now();
        let mut removed = 0usize;
        for entry in rd {
            let entry = match entry {
                Ok(entry) => entry,
                Err(e) if retry_sweep(&e) => continue,
                Err(e) => return Err(e),
            };
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if name.ends_with(".verify.lock") || name.ends_with(".demand.lock") {
                // Retire Sol-6 lock files only when no older editor has them open.
                use std::os::windows::fs::OpenOptionsExt as _;
                use windows_sys::Win32::Storage::FileSystem::{DELETE, FILE_FLAG_DELETE_ON_CLOSE};
                match File::options()
                    .access_mode(DELETE)
                    .share_mode(0)
                    .custom_flags(FILE_FLAG_DELETE_ON_CLOSE)
                    .open(&path)
                {
                    Ok(_) => {}
                    Err(e) if retry_sweep(&e) => {}
                    Err(e) => return Err(e),
                }
                continue;
            }
            let Some(owner) = name
                .strip_suffix(TMP_SUFFIX)
                .and_then(|stem| stem.rsplit_once('.'))
                .map(|(_, owner)| owner)
            else {
                continue;
            };
            let mut parts = owner.split('-');
            let (Some(pid), Some(next)) = (
                parts.next().and_then(|s| s.parse::<u32>().ok()),
                parts.next(),
            ) else {
                continue;
            };
            let start = parts.next().and_then(|_| next.parse().ok());
            let result = (|| {
                let meta = entry.metadata()?;
                if !meta.is_dir()
                    || now
                        .duration_since(meta.modified()?)
                        .map_or(true, |age| age < min_age)
                    || live_owner(pid, start, || meta.created())?
                {
                    return Ok(false);
                }
                let newest = newest_staging_write(&path, &meta)?;
                if now.duration_since(newest).map_or(true, |age| age < min_age) {
                    return Ok(false);
                }
                let marker = path.join(STAGING_HELPER_PID);
                match fs::read_to_string(&marker) {
                    Ok(text) => {
                        let mut fields = text.split_whitespace();
                        if let Some(pid) = fields.next().and_then(|s| s.parse::<u32>().ok())
                            && live_owner(pid, fields.next().and_then(|s| s.parse().ok()), || {
                                fs::metadata(&marker)?.modified()
                            })?
                        {
                            return Ok(false);
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e),
                }
                fs::remove_dir_all(&path)?;
                Ok(true)
            })();
            match result {
                Ok(true) => removed += 1,
                Ok(false) => {}
                Err(e) if retry_sweep(&e) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(removed)
    }

    /// The cache location to pass to `BestSource` for `video` (creates the directory and sweeps
    /// stale `.tmp` staging directories).
    pub fn cache_for(&self, video: &Path) -> io::Result<IndexCache> {
        fs::create_dir_all(&self.dir)?;
        let _ = self.sweep_stale_tmp_dirs(DEFAULT_TMP_STALE_AGE);
        Ok(IndexCache::File(self.dir.join(Self::key_for(video)?)))
    }

    /// Fast cache path + existing `.bsindex` entries for a single `key_for` computation,
    /// avoiding redundant content hashing and directory sweeps on the cached-open hot path.
    pub(crate) fn cache_and_entries_for_open(
        &self,
        video: &Path,
    ) -> io::Result<(IndexCache, Vec<PathBuf>)> {
        let key = Self::key_for(video)?;
        let entries = self.entries_for_key(&key)?;
        Ok((IndexCache::File(self.dir.join(key)), entries))
    }

    /// Ensures the cache directory exists and sweeps stale `.tmp` staging directories.
    pub(crate) fn ensure_dir_and_sweep(&self) -> io::Result<()> {
        fs::create_dir_all(&self.dir)?;
        let _ = self.sweep_stale_tmp_dirs(DEFAULT_TMP_STALE_AGE);
        Ok(())
    }

    /// Index files matching a precomputed content key.
    pub(crate) fn entries_for_key(&self, key: &str) -> io::Result<Vec<PathBuf>> {
        let rd = match fs::read_dir(&self.dir) {
            Ok(rd) => rd,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        let mut out = Vec::new();
        for e in rd.flatten() {
            if e.file_name()
                .to_str()
                .is_some_and(|n| matches_key_entry(n, key))
            {
                out.push(e.path());
            }
        }
        Ok(out)
    }

    /// Marks already-resolved cache entry paths as recently used without re-hashing or rescanning.
    pub(crate) fn touch_paths(paths: &[PathBuf]) -> io::Result<()> {
        let now = SystemTime::now();
        for p in paths {
            File::options().write(true).open(p)?.set_modified(now)?;
        }
        Ok(())
    }

    /// Index files belonging to `video` (one per indexed track).
    pub fn entries_for(&self, video: &Path) -> io::Result<Vec<PathBuf>> {
        let key = Self::key_for(video)?;
        self.entries_for_key(&key)
    }

    /// Whether some track of `video` has a cached index.
    #[must_use]
    pub fn has_index(&self, video: &Path) -> bool {
        let Ok(key) = Self::key_for(video) else {
            return false;
        };
        let Ok(rd) = fs::read_dir(&self.dir) else {
            return false;
        };
        rd.flatten().any(|e| {
            e.file_name()
                .to_str()
                .is_some_and(|n| matches_key_entry(n, &key))
        })
    }

    /// Marks `video`'s entries as recently used.
    pub fn touch(&self, video: &Path) -> io::Result<()> {
        let entries = self.entries_for(video)?;
        Self::touch_paths(&entries)
    }

    /// Deletes all cached `.bsindex` files belonging to `video` (e.g., before rebuilding after
    /// detecting corruption). Returns the number of files deleted.
    pub fn remove_entries_for(&self, video: &Path) -> io::Result<usize> {
        let mut removed = 0;
        for p in self.entries_for(video)? {
            if remove_file_retrying(&p) {
                removed += 1;
            }
        }
        Ok(removed)
    }

    /// Deletes least recently used entries until the store fits in its limit.
    /// Returns the number of bytes removed.
    pub fn enforce_limit(&self) -> io::Result<u64> {
        self.enforce_limit_preserving(None)
    }

    /// Deletes least recently used entries until the store fits in `max_bytes`, keeping `keep`'s
    /// entries out of eviction when non-`None`. Returns the number of bytes removed.
    pub fn enforce_limit_preserving(&self, keep: Option<&Path>) -> io::Result<u64> {
        let _ = self.sweep_stale_tmp_dirs(DEFAULT_TMP_STALE_AGE);
        let keep_key = keep.and_then(|v| Self::key_for(v).ok());
        let mut entries = self.list()?;
        let mut total: u64 = entries.iter().map(|(_, len, _)| *len).sum();
        entries.sort_by_key(|(_, _, t)| *t);
        let mut removed = 0;
        for (p, len, _) in entries {
            if total <= self.max_bytes {
                break;
            }
            let protected = keep_key.as_deref().is_some_and(|key| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| matches_key_entry(n, key))
            });
            if protected {
                continue;
            }
            if remove_file_retrying(&p) {
                total = total.saturating_sub(len);
                removed += len;
            }
        }
        Ok(removed)
    }

    fn list(&self) -> io::Result<Vec<(PathBuf, u64, SystemTime)>> {
        let rd = match fs::read_dir(&self.dir) {
            Ok(rd) => rd,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        let mut out = Vec::new();
        for e in rd.flatten() {
            let p = e.path();
            if !p.to_string_lossy().ends_with(SUFFIX) {
                continue;
            }
            if let Ok(m) = e.metadata() {
                out.push((p, m.len(), m.modified().unwrap_or(UNIX_EPOCH)));
            }
        }
        Ok(out)
    }
}

fn remove_file_retrying(path: &Path) -> bool {
    for attempt in 0..8u32 {
        match fs::remove_file(path) {
            Ok(()) => return true,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return true,
            Err(e) if retry_sweep(&e) && attempt < 7 => {
                std::thread::sleep(Duration::from_millis(10 * u64::from(attempt + 1)));
            }
            Err(_) => return false,
        }
    }
    false
}

fn retry_sweep(error: &io::Error) -> bool {
    use windows_sys::Win32::Foundation::{ERROR_DELETE_PENDING, ERROR_SHARING_VIOLATION};
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
    ) || matches!(
        error.raw_os_error().map(i32::cast_unsigned),
        Some(ERROR_DELETE_PENDING | ERROR_SHARING_VIOLATION)
    )
}

fn live_owner(
    pid: u32,
    expected: Option<u64>,
    legacy_created: impl FnOnce() -> io::Result<SystemTime>,
) -> io::Result<bool> {
    const UNIX_EPOCH_FILETIME: u64 = 116_444_736_000_000_000;
    let Some(actual) = crate::ffi::win::process_start_time(pid)? else {
        return Ok(false);
    };
    if let Some(expected) = expected {
        return Ok(actual == expected);
    }
    // Legacy markers had no creation token. A process created after the marker
    // cannot own it, even if Windows has since recycled the PID.
    let ticks = actual.saturating_sub(UNIX_EPOCH_FILETIME);
    let started = UNIX_EPOCH
        + Duration::from_secs(ticks / 10_000_000)
        + Duration::from_nanos((ticks % 10_000_000) * 100);
    Ok(started <= legacy_created()?)
}

fn newest_staging_write(path: &Path, meta: &fs::Metadata) -> io::Result<SystemTime> {
    let mut newest = meta.modified()?;
    for entry in fs::read_dir(path)? {
        newest = newest.max(entry?.metadata()?.modified()?);
    }
    Ok(newest)
}

fn read_up_to(f: &mut File, buf: &mut [u8]) -> io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match f.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// W21: test builds keep the default index store in the per-process temp profile, never in
    /// the owner's real `%LOCALAPPDATA%\hlouis-sub-edit\bsindex`.
    #[test]
    fn w21_default_location_is_the_temp_test_profile_in_tests() {
        let store = IndexStore::default_location().expect("location");
        assert!(
            store.dir().starts_with(std::env::temp_dir()),
            "{}",
            store.dir().display()
        );
        if let Some(local) = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
            let real = PathBuf::from(local).join("hlouis-sub-edit");
            assert!(!store.dir().starts_with(real), "{}", store.dir().display());
        }
    }

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("hlouis-store-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn key_tracks_content_size_and_version_ignoring_mtime_and_rename() {
        let d = tmp("key");
        let f = d.join("a.mkv");
        let mut data = vec![1u8; 512 * 1024];
        fs::write(&f, &data).unwrap();
        let k1 = IndexStore::key_for_with_version(&f, 2300).unwrap();
        assert!(k1.starts_with("bs2300-v2-"));
        assert_eq!(k1, IndexStore::key_for_with_version(&f, 2300).unwrap());

        // 1. Version prefix change invalidates key.
        assert_ne!(k1, IndexStore::key_for_with_version(&f, 2400).unwrap());

        // 2. Mtime change alone keeps the same key.
        let orig_mtime = fs::metadata(&f).unwrap().modified().unwrap();
        File::options()
            .write(true)
            .open(&f)
            .unwrap()
            .set_modified(orig_mtime - Duration::from_secs(60))
            .unwrap();
        assert_eq!(k1, IndexStore::key_for_with_version(&f, 2300).unwrap());

        // 3. Content byte change at 25% and 75% offsets changes the key.
        data[512 * 1024 / 4 + 16] = 9;
        fs::write(&f, &data).unwrap();
        let k_q1 = IndexStore::key_for_with_version(&f, 2300).unwrap();
        assert_ne!(k1, k_q1);

        data[(512 * 1024 / 4) * 3 + 16] = 7;
        fs::write(&f, &data).unwrap();
        let k_q3 = IndexStore::key_for_with_version(&f, 2300).unwrap();
        assert_ne!(k_q1, k_q3);

        // 4. Size change.
        data.push(1);
        fs::write(&f, &data).unwrap();
        let k_size = IndexStore::key_for_with_version(&f, 2300).unwrap();
        assert_ne!(k_q3, k_size);

        // 5. Rename keeps the same key.
        let f2 = d.join("b.mkv");
        fs::rename(&f, &f2).unwrap();
        assert_eq!(k_size, IndexStore::key_for_with_version(&f2, 2300).unwrap());
    }

    #[test]
    fn sweep_stale_tmp_dirs_respects_age_and_own_pid() {
        use std::os::windows::fs::OpenOptionsExt as _;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_WRITE_ATTRIBUTES,
        };

        let d = tmp("sweep");
        let store = IndexStore::new(d.clone(), IndexStore::DEFAULT_MAX_BYTES);
        let stale = d.join("abc.999999-0.tmp");
        let fresh = d.join("def.999999-1.tmp");
        let own = d.join(format!("ghi.{}-0.tmp", std::process::id()));
        fs::create_dir_all(&stale).unwrap();
        fs::write(stale.join("video.0.bsindex"), b"partial").unwrap();
        fs::create_dir_all(&fresh).unwrap();
        fs::create_dir_all(&own).unwrap();

        // Both dirs are fresh right now: 1-hour guard removes nothing.
        assert_eq!(
            store.sweep_stale_tmp_dirs(DEFAULT_TMP_STALE_AGE).unwrap(),
            0
        );
        assert!(stale.exists() && fresh.exists() && own.exists());

        let old = SystemTime::now() - Duration::from_hours(2);
        let backdate_dir = |path: &Path| {
            File::options()
                .access_mode(FILE_WRITE_ATTRIBUTES)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
                .open(path)
                .unwrap()
                .set_modified(old)
                .unwrap();
        };
        backdate_dir(&stale);
        backdate_dir(&own);
        assert_eq!(
            store.sweep_stale_tmp_dirs(DEFAULT_TMP_STALE_AGE).unwrap(),
            0
        );
        File::options()
            .write(true)
            .open(stale.join("video.0.bsindex"))
            .unwrap()
            .set_modified(old)
            .unwrap();
        assert_eq!(
            store.sweep_stale_tmp_dirs(DEFAULT_TMP_STALE_AGE).unwrap(),
            1
        );
        assert!(!stale.exists());
        assert!(fresh.exists() && own.exists());
    }

    #[test]
    fn sweep_skips_shared_stage_and_reclaims_reused_pid_and_legacy_locks() {
        use std::os::windows::fs::OpenOptionsExt as _;
        let d = tmp("sweep-contended");
        let store = IndexStore::new(d.clone(), IndexStore::DEFAULT_MAX_BYTES);
        let locked = d.join("abc.999999-0.tmp");
        fs::create_dir(&locked).unwrap();
        let marker = locked.join(STAGING_HELPER_PID);
        fs::write(&marker, b"999999 1").unwrap();
        let held = File::options()
            .read(true)
            .share_mode(0)
            .open(marker)
            .unwrap();

        let reused = d.join(format!("abc.{}-1-0.tmp", std::process::id()));
        fs::create_dir(&reused).unwrap();
        let old_lock = d.join("abc.verify.lock");
        fs::write(&old_lock, b"").unwrap();
        let old_lock_held = File::open(&old_lock).unwrap();
        assert_eq!(store.sweep_stale_tmp_dirs(Duration::ZERO).unwrap(), 1);
        assert!(locked.exists() && old_lock.exists());
        assert!(!reused.exists());

        drop((held, old_lock_held));
        assert_eq!(store.sweep_stale_tmp_dirs(Duration::ZERO).unwrap(), 1);
        assert!(!locked.exists() && !old_lock.exists());
        fs::remove_dir(&d).unwrap();
    }

    #[test]
    fn lru_cleanup_preserves_active_video_when_requested() {
        let d = tmp("lru_preserve");
        let store = IndexStore::new(d.clone(), 150);
        let active = d.join("active.mkv");
        fs::write(&active, vec![7u8; 1024]).unwrap();
        let active_key = IndexStore::key_for(&active).unwrap();
        let active_idx = d.join(format!("{active_key}.0.bsindex"));
        let other_idx = d.join("other.0.bsindex");
        fs::write(&active_idx, vec![0u8; 100]).unwrap();
        fs::write(&other_idx, vec![0u8; 100]).unwrap();
        let now = SystemTime::now();
        File::options()
            .write(true)
            .open(&active_idx)
            .unwrap()
            .set_modified(now - Duration::from_secs(500))
            .unwrap();
        File::options()
            .write(true)
            .open(&other_idx)
            .unwrap()
            .set_modified(now)
            .unwrap();

        // Even though active_idx is older, preserving `active` evicts `other` instead.
        assert_eq!(store.enforce_limit_preserving(Some(&active)).unwrap(), 100);
        assert!(active_idx.exists());
        assert!(!other_idx.exists());
        assert!(store.remove_entries_for(&active).unwrap() >= 1);
        assert!(!active_idx.exists());
    }

    #[test]
    fn lru_cleanup_removes_oldest_first() {
        let d = tmp("lru");
        let store = IndexStore::new(d.clone(), 250);
        let now = SystemTime::now();
        for (i, name) in ["old", "mid", "new"].iter().enumerate() {
            let p = d.join(format!("{name}.0.bsindex"));
            fs::write(&p, vec![0u8; 100]).unwrap();
            let age = Duration::from_secs(1000 * (3 - i as u64));
            File::options()
                .write(true)
                .open(&p)
                .unwrap()
                .set_modified(now - age)
                .unwrap();
        }
        assert_eq!(store.enforce_limit().unwrap(), 100);
        assert!(!d.join("old.0.bsindex").exists());
        assert!(d.join("mid.0.bsindex").exists());
        assert!(d.join("new.0.bsindex").exists());
    }
}
