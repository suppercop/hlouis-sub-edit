//! Block-indexed decoded-audio RAM + optional disk-spill cache with LRU eviction and
//! thread-safe concurrent readers (mirrors Aegisub `src/audio_provider_ram.cpp`,
//! `src/audio_provider_hd.cpp`, and `src/audio_provider_lock.cpp`).
//!
//! Uses 65,536-frame blocks (256 KiB for 48 kHz stereo `i16`) so metadata overhead is < 0.05% of
//! cached audio, hot 100 ms reads take ~1–3 µs, and memory fill exceeds 1 GB/s.

#![deny(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

#[cfg(windows)]
#[allow(unsafe_code)]
mod ffi {
    use std::fs::File;
    use std::os::windows::io::AsRawHandle;

    const FSCTL_SET_SPARSE: u32 = 0x0009_00C4;
    #[cfg(test)]
    const FILE_ATTRIBUTE_SPARSE_FILE: u32 = 0x0200;

    #[cfg(test)]
    #[repr(C)]
    #[allow(non_snake_case)]
    struct ByHandleFileInformation {
        dwFileAttributes: u32,
        ftCreationTime: [u32; 2],
        ftLastAccessTime: [u32; 2],
        ftLastWriteTime: [u32; 2],
        dwVolumeSerialNumber: u32,
        nFileSizeHigh: u32,
        nFileSizeLow: u32,
        nNumberOfLinks: u32,
        nFileIndexHigh: u32,
        nFileIndexLow: u32,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn DeviceIoControl(
            h_device: *mut core::ffi::c_void,
            dw_io_control_code: u32,
            lp_in_buffer: *mut core::ffi::c_void,
            n_in_buffer_size: u32,
            lp_out_buffer: *mut core::ffi::c_void,
            n_out_buffer_size: u32,
            lp_bytes_returned: *mut u32,
            lp_overlapped: *mut core::ffi::c_void,
        ) -> i32;

        #[cfg(test)]
        fn GetFileInformationByHandle(
            h_file: *mut core::ffi::c_void,
            lp_file_information: *mut ByHandleFileInformation,
        ) -> i32;
    }

    /// Marks the open spill file sparse (`FSCTL_SET_SPARSE`) so random EOF writes do not
    /// zero-fill multi-gigabyte holes on NTFS.
    pub fn try_mark_sparse(file: &File) -> bool {
        let mut bytes_returned: u32 = 0;
        // SAFETY: `file.as_raw_handle()` is an open valid file handle for the duration of this
        // synchronous `FSCTL_SET_SPARSE` call; input/output buffers are null with zero lengths and
        // `bytes_returned` is valid initialized stack memory.
        let ok = unsafe {
            DeviceIoControl(
                file.as_raw_handle(),
                FSCTL_SET_SPARSE,
                core::ptr::null_mut(),
                0,
                core::ptr::null_mut(),
                0,
                &raw mut bytes_returned,
                core::ptr::null_mut(),
            )
        };
        ok != 0
    }

    #[cfg(test)]
    pub fn is_sparse(file: &File) -> Option<bool> {
        let mut info = ByHandleFileInformation {
            dwFileAttributes: 0,
            ftCreationTime: [0; 2],
            ftLastAccessTime: [0; 2],
            ftLastWriteTime: [0; 2],
            dwVolumeSerialNumber: 0,
            nFileSizeHigh: 0,
            nFileSizeLow: 0,
            nNumberOfLinks: 0,
            nFileIndexHigh: 0,
            nFileIndexLow: 0,
        };
        // SAFETY: `file.as_raw_handle()` is a valid open file handle and `info` is an
        // initialized `BY_HANDLE_FILE_INFORMATION` struct with matching layout.
        let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle(), &raw mut info) };
        if ok != 0 {
            Some((info.dwFileAttributes & FILE_ATTRIBUTE_SPARSE_FILE) != 0)
        } else {
            None
        }
    }
}

use std::fs::File;
#[cfg(not(unix))]
use std::io::{Read, Seek, SeekFrom, Write};
#[cfg(unix)]
use std::os::unix::fs::FileExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::{self, JoinHandle};
use thiserror::Error;

pub mod priority;
pub use priority::{
    BlockWindow, PlayStartDecision, PlayStartWaitPolicy, PriorityCoalescer, PriorityRequest,
};

/// Default frames per cache block (`65_536` frames ≈ 1.365 s at 48 kHz; 256 KiB stereo `i16`).
pub const DEFAULT_BLOCK_FRAMES: usize = 65_536;

/// Default upper bound on disk spill bytes (`1 GiB`) to prevent multi-gigabyte `%TEMP%` exhaustion.
pub const DEFAULT_MAX_SPILL_BYTES: u64 = 1024 * 1024 * 1024;

/// Errors returned by `audio-cache`.
#[derive(Debug, Error)]
pub enum AudioCacheError {
    /// Invalid configuration (e.g. 0 channels or 0 block size).
    #[error("invalid audio cache configuration: {0}")]
    InvalidConfig(&'static str),
    /// Spill file I/O failure.
    #[error("disk spill I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// Internal lock poisoned.
    #[error("audio cache lock poisoned")]
    LockPoisoned,
    /// Producer decoder error.
    #[error("decoder producer error: {0}")]
    Producer(String),
}

/// Sealed trait for supported PCM sample types (`i16` and `f32`).
pub trait PcmSample: Copy + Default + Send + Sync + 'static {
    /// Byte size per sample (`2` for `i16`, `4` for `f32`).
    const BYTES: usize;
    /// Encodes a slice of samples into little-endian bytes inside `dst`.
    fn write_le_bytes(src: &[Self], dst: &mut Vec<u8>);
    /// Decodes little-endian bytes from `src` into `dst`.
    fn read_le_bytes(src: &[u8], dst: &mut [Self]);
}

impl PcmSample for i16 {
    const BYTES: usize = 2;

    #[inline]
    fn write_le_bytes(src: &[Self], dst: &mut Vec<u8>) {
        let byte_len = src.len().saturating_mul(2);
        if dst.len() < byte_len {
            dst.resize(byte_len, 0);
        } else {
            dst.truncate(byte_len);
        }
        for (chunk, &s) in dst.as_chunks_mut::<2>().0.iter_mut().zip(src.iter()) {
            *chunk = s.to_le_bytes();
        }
    }

    #[inline]
    fn read_le_bytes(src: &[u8], dst: &mut [Self]) {
        let chunks = src.as_chunks::<2>().0;
        let count = dst.len().min(chunks.len());
        for (out, chunk) in dst[..count].iter_mut().zip(&chunks[..count]) {
            *out = Self::from_le_bytes(*chunk);
        }
        if count < dst.len() {
            dst[count..].fill(0);
        }
    }
}

impl PcmSample for f32 {
    const BYTES: usize = 4;

    #[inline]
    fn write_le_bytes(src: &[Self], dst: &mut Vec<u8>) {
        let byte_len = src.len().saturating_mul(4);
        if dst.len() < byte_len {
            dst.resize(byte_len, 0);
        } else {
            dst.truncate(byte_len);
        }
        for (chunk, &s) in dst.as_chunks_mut::<4>().0.iter_mut().zip(src.iter()) {
            *chunk = s.to_le_bytes();
        }
    }

    #[inline]
    fn read_le_bytes(src: &[u8], dst: &mut [Self]) {
        let chunks = src.as_chunks::<4>().0;
        let count = dst.len().min(chunks.len());
        for (out, chunk) in dst[..count].iter_mut().zip(&chunks[..count]) {
            *out = Self::from_le_bytes(*chunk);
        }
        if count < dst.len() {
            dst[count..].fill(0.0);
        }
    }
}

/// Configuration for [`AudioCache`].
#[derive(Debug, Clone)]
pub struct AudioCacheConfig {
    pub sample_rate: u32,
    pub channels: u16,
    pub total_frames: u64,
    pub block_frames: usize,
    /// Maximum RAM budget in bytes for cached PCM blocks (e.g. `256 * 1024 * 1024`).
    pub max_ram_bytes: usize,
    /// Optional directory for a disk spill file when blocks are evicted from RAM.
    pub spill_dir: Option<PathBuf>,
}

impl AudioCacheConfig {
    /// Convenience constructor with default 65,536-frame blocks.
    #[must_use]
    pub const fn new(
        sample_rate: u32,
        channels: u16,
        total_frames: u64,
        max_ram_bytes: usize,
    ) -> Self {
        Self {
            sample_rate,
            channels,
            total_frames,
            block_frames: DEFAULT_BLOCK_FRAMES,
            max_ram_bytes,
            spill_dir: None,
        }
    }
}

/// Occupancy state of a single [`AudioCache`] block.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BlockState {
    /// Block has not been decoded yet.
    #[default]
    Empty,
    /// Block was decoded on demand via a seek window (may be overwritten by [`Self::Exact`]).
    Provisional,
    /// Block was decoded sequentially from the audio origin (never overwritten by provisional).
    Exact,
}

const LRU_NONE: u32 = u32::MAX;

struct BlockSlot<S: PcmSample> {
    data: Option<Box<[S]>>,
    revision: u64,
    spilled_bytes: usize,
    lru_prev: u32,
    lru_next: u32,
    state: BlockState,
    on_disk: bool,
    spilling: bool,
    in_lru: bool,
    /// Second-chance (CLOCK) bit set on hot shared-lock reads without acquiring a write lock.
    referenced: AtomicBool,
}

impl<S: PcmSample> BlockSlot<S> {
    #[inline]
    const fn empty() -> Self {
        Self {
            data: None,
            revision: 0,
            spilled_bytes: 0,
            lru_prev: LRU_NONE,
            lru_next: LRU_NONE,
            state: BlockState::Empty,
            on_disk: false,
            spilling: false,
            in_lru: false,
            referenced: AtomicBool::new(false),
        }
    }
}

struct SpillStore {
    file: Option<File>,
    read_scratch: Vec<u8>,
    on_io: Option<Arc<dyn Fn() + Send + Sync>>,
    #[cfg(test)]
    fail_spill_write: bool,
}

enum BudgetOutcome<S> {
    Ready(Option<Box<[S]>>),
    NeedSpill(usize, u64, Vec<u8>),
    WaitOnSpill,
}

struct CacheInner<S: PcmSample> {
    slots: Vec<BlockSlot<S>>,
    total_frames: u64,
    sequential_frontier_block: usize,
    revision_clock: u64,
    ram_bytes: usize,
    spilled_bytes: u64,
    has_spill_file: bool,
    spilling_count: usize,
    io_scratch: Vec<u8>,
    /// Least-recently-used RAM-resident slot index (`LRU_NONE` when empty).
    lru_head: u32,
    /// Most-recently-used RAM-resident slot index (`LRU_NONE` when empty).
    lru_tail: u32,
    /// Number of slots currently linked into the intrusive LRU list.
    lru_len: usize,
}

impl<S: PcmSample> CacheInner<S> {
    #[inline]
    fn set_spilling(&mut self, idx: usize, val: bool) {
        if let Some(slot) = self.slots.get_mut(idx)
            && slot.spilling != val
        {
            slot.spilling = val;
            if val {
                self.spilling_count += 1;
            } else {
                self.spilling_count = self.spilling_count.saturating_sub(1);
            }
        }
    }

    #[inline]
    fn lru_unlink(&mut self, idx: usize) {
        if !self.slots[idx].in_lru {
            return;
        }
        let prev = self.slots[idx].lru_prev;
        let next = self.slots[idx].lru_next;
        if prev == LRU_NONE {
            self.lru_head = next;
        } else {
            self.slots[prev as usize].lru_next = next;
        }
        if next == LRU_NONE {
            self.lru_tail = prev;
        } else {
            self.slots[next as usize].lru_prev = prev;
        }
        self.slots[idx].lru_prev = LRU_NONE;
        self.slots[idx].lru_next = LRU_NONE;
        self.slots[idx].in_lru = false;
        self.lru_len -= 1;
    }

    #[inline(always)]
    #[allow(clippy::inline_always)]
    fn lru_push_back(&mut self, idx: usize) {
        let Ok(idx_u32) = u32::try_from(idx) else {
            return;
        };
        if self.slots[idx].in_lru {
            if self.lru_tail == idx_u32 {
                return;
            }
            // Fast move-to-tail: splice out of current position and append without mutating lru_len.
            let prev = self.slots[idx].lru_prev;
            let next = self.slots[idx].lru_next;
            if prev == LRU_NONE {
                self.lru_head = next;
            } else {
                self.slots[prev as usize].lru_next = next;
            }
            // `idx_u32 != lru_tail`, so `next != LRU_NONE`.
            self.slots[next as usize].lru_prev = prev;
            let old_tail = self.lru_tail;
            self.slots[old_tail as usize].lru_next = idx_u32;
            self.slots[idx].lru_prev = old_tail;
            self.slots[idx].lru_next = LRU_NONE;
            self.lru_tail = idx_u32;
            return;
        }
        let old_tail = self.lru_tail;
        self.slots[idx].lru_prev = old_tail;
        self.slots[idx].lru_next = LRU_NONE;
        self.slots[idx].in_lru = true;
        if old_tail == LRU_NONE {
            self.lru_head = idx_u32;
        } else {
            self.slots[old_tail as usize].lru_next = idx_u32;
        }
        self.lru_tail = idx_u32;
        self.lru_len += 1;
    }

    /// Selects a RAM-resident eviction victim using CLOCK (second-chance) over the intrusive LRU
    /// list so hot shared-lock reads keep blocks alive without taking a write lock per read.
    ///
    /// Uses `AtomicBool::get_mut` under the exclusive write lock to avoid atomic RMW overhead.
    #[inline]
    fn lru_find_victim(&mut self, mut skip: impl FnMut(usize) -> bool) -> Option<usize> {
        // Common fast path: head of LRU is unskipped, resident, and unreferenced.
        let head = self.lru_head;
        if head != LRU_NONE {
            let idx = head as usize;
            if !skip(idx)
                && !self.slots[idx].spilling
                && self.slots[idx].data.is_some()
                && !*self.slots[idx].referenced.get_mut()
            {
                return Some(idx);
            }
        }
        let mut cur = head;
        let mut visited = 0usize;
        let limit = self.lru_len;
        while cur != LRU_NONE && visited < limit {
            visited += 1;
            let idx = cur as usize;
            let next = self.slots[idx].lru_next;
            if !skip(idx) && !self.slots[idx].spilling && self.slots[idx].data.is_some() {
                let referenced = self.slots[idx].referenced.get_mut();
                if *referenced {
                    *referenced = false;
                    self.lru_push_back(idx);
                } else {
                    return Some(idx);
                }
            }
            cur = next;
        }
        // Pass 2: every unskipped resident block had `referenced == true` (now cleared).
        let mut cur = self.lru_head;
        while cur != LRU_NONE {
            let idx = cur as usize;
            if !skip(idx) && !self.slots[idx].spilling && self.slots[idx].data.is_some() {
                return Some(idx);
            }
            cur = self.slots[idx].lru_next;
        }
        None
    }
}

/// Thread-safe, block-indexed decoded-audio cache with LRU eviction and optional disk spill.
pub struct AudioCache<S: PcmSample> {
    // Hot lock-free and read-only geometry fields grouped for L1 cache locality.
    total_frames: AtomicU64,
    sequential_frontier: AtomicU64,
    block_shift: Option<u32>,
    block_mask: u64,
    channels_shift: Option<u32>,
    channels_mask: usize,
    block_samples: usize,
    block_bytes: usize,
    inner: RwLock<CacheInner<S>>,
    spill: Mutex<SpillStore>,
    max_spill_bytes: AtomicU64,
    spilled_bytes: AtomicU64,
    spill_disabled: AtomicBool,
    config: AudioCacheConfig,
}

impl<S: PcmSample> AudioCache<S> {
    /// Creates a new [`AudioCache`] for `config`.
    ///
    /// # Errors
    /// Returns [`AudioCacheError`] if config parameters are invalid or spill-file creation fails.
    pub fn new(config: AudioCacheConfig) -> Result<Self, AudioCacheError> {
        if config.channels == 0 || config.sample_rate == 0 || config.block_frames == 0 {
            return Err(AudioCacheError::InvalidConfig(
                "sample_rate, channels, and block_frames must be non-zero",
            ));
        }
        let ch = usize::from(config.channels);
        let block_samples =
            config
                .block_frames
                .checked_mul(ch)
                .ok_or(AudioCacheError::InvalidConfig(
                    "block_samples overflows usize",
                ))?;
        let block_bytes =
            block_samples
                .checked_mul(S::BYTES)
                .ok_or(AudioCacheError::InvalidConfig(
                    "block_bytes overflows usize",
                ))?;
        let num_blocks_u64 = config
            .total_frames
            .div_ceil(config.block_frames as u64)
            .max(1);
        if num_blocks_u64 >= u64::from(LRU_NONE) {
            return Err(AudioCacheError::InvalidConfig(
                "total_frames exceeds maximum block index",
            ));
        }
        let num_blocks = usize::try_from(num_blocks_u64)
            .map_err(|_| AudioCacheError::InvalidConfig("total_frames exceeds address space"))?;

        // Create spill directory and delete-on-close spill file lazily on first eviction so
        // startup never touches disk I/O while the track fits in RAM.
        let initial_total = config.total_frames;
        let mut slots = Vec::with_capacity(num_blocks);
        slots.resize_with(num_blocks, BlockSlot::empty);

        let block_shift = config
            .block_frames
            .is_power_of_two()
            .then(|| config.block_frames.trailing_zeros());
        let block_mask = (config.block_frames as u64).saturating_sub(1);
        let channels_shift = ch.is_power_of_two().then(|| ch.trailing_zeros());
        let channels_mask = ch - 1;
        Ok(Self {
            total_frames: AtomicU64::new(initial_total),
            sequential_frontier: AtomicU64::new(0),
            block_shift,
            block_mask,
            channels_shift,
            channels_mask,
            block_samples,
            block_bytes,
            inner: RwLock::new(CacheInner {
                slots,
                total_frames: initial_total,
                sequential_frontier_block: 0,
                revision_clock: 1,
                ram_bytes: 0,
                spilled_bytes: 0,
                has_spill_file: false,
                spilling_count: 0,
                io_scratch: Vec::new(),
                lru_head: LRU_NONE,
                lru_tail: LRU_NONE,
                lru_len: 0,
            }),
            spill: Mutex::new(SpillStore {
                file: None,
                read_scratch: Vec::new(),
                on_io: None,
                #[cfg(test)]
                fail_spill_write: false,
            }),
            max_spill_bytes: AtomicU64::new(DEFAULT_MAX_SPILL_BYTES),
            spilled_bytes: AtomicU64::new(0),
            spill_disabled: AtomicBool::new(false),
            config,
        })
    }

    /// Configures the maximum byte cap for disk spill before evictions fall back to RAM-only.
    pub fn set_max_spill_bytes(&self, max_bytes: u64) {
        self.max_spill_bytes.store(max_bytes, Ordering::Release);
    }

    /// Configured maximum byte cap for disk spill.
    #[inline]
    #[must_use]
    pub fn max_spill_bytes(&self) -> u64 {
        self.max_spill_bytes.load(Ordering::Acquire)
    }

    /// Total bytes currently stored in the disk spill file.
    #[inline]
    #[must_use]
    pub fn spilled_bytes(&self) -> u64 {
        self.spilled_bytes.load(Ordering::Acquire)
    }

    /// Returns `true` if disk spilling was disabled due to an I/O / disk-full error.
    #[inline]
    #[must_use]
    pub fn spill_disabled(&self) -> bool {
        self.spill_disabled.load(Ordering::Acquire)
    }

    /// Installs an observer invoked whenever disk spill read/write I/O runs (testing/diagnostics).
    #[doc(hidden)]
    pub fn set_spill_io_hook(&self, hook: Option<Arc<dyn Fn() + Send + Sync>>) {
        if let Ok(mut spill) = self.spill.lock() {
            spill.on_io = hook;
        }
    }

    #[cfg(test)]
    pub fn set_fail_spill_write_for_test(&self, fail: bool) {
        if let Ok(mut spill) = self.spill.lock() {
            spill.fail_spill_write = fail;
        }
    }

    #[inline(always)]
    #[allow(clippy::inline_always)]
    fn frame_to_block(&self, frame: u64) -> usize {
        let idx = if let Some(shift) = self.block_shift {
            frame >> shift
        } else {
            frame / (self.config.block_frames as u64)
        };
        usize::try_from(idx).unwrap_or(usize::MAX)
    }

    #[inline(always)]
    #[allow(clippy::inline_always)]
    fn frame_in_block(&self, frame: u64) -> usize {
        let off = if self.block_shift.is_some() {
            frame & self.block_mask
        } else {
            frame % (self.config.block_frames as u64)
        };
        usize::try_from(off).unwrap_or(0)
    }

    #[inline(always)]
    #[allow(clippy::inline_always)]
    fn samples_to_frames(&self, samples: usize) -> usize {
        if let Some(shift) = self.channels_shift {
            samples >> shift
        } else {
            samples / usize::from(self.config.channels)
        }
    }

    #[inline(always)]
    #[allow(clippy::inline_always)]
    fn frames_to_samples(&self, frames: usize) -> usize {
        if let Some(shift) = self.channels_shift {
            frames << shift
        } else {
            frames * usize::from(self.config.channels)
        }
    }

    #[inline(always)]
    #[allow(clippy::inline_always)]
    fn samples_aligned_to_channels(&self, samples: usize) -> bool {
        if self.channels_shift.is_some() {
            (samples & self.channels_mask) == 0
        } else {
            samples.is_multiple_of(usize::from(self.config.channels))
        }
    }

    /// Returns the cache configuration.
    #[inline]
    #[must_use]
    pub const fn config(&self) -> &AudioCacheConfig {
        &self.config
    }

    /// Current total frame capacity of the cache (grows if real decoded audio exceeds the
    /// initial header estimate, and shrinks to the exact decoded length via
    /// [`Self::set_exact_total_frames`] on EOF).
    #[inline]
    #[must_use]
    pub fn total_frames(&self) -> u64 {
        self.total_frames.load(Ordering::Acquire)
    }

    /// Sets the exact decoded total frame length of the cache (for example on VBR container EOF
    /// when the initial header duration overestimated the actual decoded sample count).
    ///
    /// Unlike block writes (which only grow [`Self::total_frames`]), this method may shrink
    /// `total_frames`, releasing any cached blocks strictly past `exact_frames` and clamping
    /// [`Self::sequential_frontier`] so readers and audio playback stop cleanly at EOF without
    /// reading trailing zero padding.
    ///
    /// # Errors
    /// Returns [`AudioCacheError::InvalidConfig`] if `exact_frames` exceeds the maximum block
    /// index, or [`AudioCacheError::LockPoisoned`] if the cache lock is poisoned.
    pub fn set_exact_total_frames(&self, exact_frames: u64) -> Result<(), AudioCacheError> {
        let bf = self.config.block_frames as u64;
        let needed_blocks_u64 = exact_frames.div_ceil(bf).max(1);
        if needed_blocks_u64 >= u64::from(LRU_NONE) {
            return Err(AudioCacheError::InvalidConfig(
                "total_frames exceeds maximum block index",
            ));
        }
        let keep_slots = usize::try_from(needed_blocks_u64)
            .map_err(|_| AudioCacheError::InvalidConfig("total_frames exceeds address space"))?;
        let live_blocks = if exact_frames == 0 { 0 } else { keep_slots };

        let mut dropped_buffers: Vec<Box<[S]>> = Vec::new();
        {
            let mut inner = self
                .inner
                .write()
                .map_err(|_| AudioCacheError::LockPoisoned)?;

            if live_blocks < inner.slots.len() {
                for idx in live_blocks..inner.slots.len() {
                    if inner.slots[idx].spilling {
                        inner.set_spilling(idx, false);
                    }
                    inner.lru_unlink(idx);
                    *inner.slots[idx].referenced.get_mut() = false;
                    if let Some(data) = inner.slots[idx].data.take() {
                        inner.ram_bytes = inner.ram_bytes.saturating_sub(data.len() * S::BYTES);
                        dropped_buffers.push(data);
                    }
                    if inner.slots[idx].on_disk && inner.slots[idx].spilled_bytes > 0 {
                        inner.spilled_bytes = inner
                            .spilled_bytes
                            .saturating_sub(inner.slots[idx].spilled_bytes as u64);
                    }
                    inner.slots[idx].on_disk = false;
                    inner.slots[idx].spilled_bytes = 0;
                    inner.slots[idx].state = BlockState::Empty;
                    inner.slots[idx].revision = inner.revision_clock;
                    inner.revision_clock = inner.revision_clock.wrapping_add(1);
                }
                self.spilled_bytes
                    .store(inner.spilled_bytes, Ordering::Release);
                if keep_slots < inner.slots.len() {
                    inner.slots.truncate(keep_slots);
                }
            }

            inner.total_frames = exact_frames;
            self.total_frames.store(exact_frames, Ordering::Release);

            let max_full_blocks = usize::try_from(exact_frames / bf).unwrap_or(usize::MAX);
            if inner.sequential_frontier_block > max_full_blocks {
                inner.sequential_frontier_block = max_full_blocks;
            }
            let full_end = (inner.sequential_frontier_block as u64).saturating_mul(bf);
            let tail_exact = inner
                .slots
                .get(inner.sequential_frontier_block)
                .filter(|s| s.state == BlockState::Exact)
                .map_or(0, |s| self.slot_frames(s));
            let frontier = full_end.saturating_add(tail_exact).min(exact_frames);
            self.sequential_frontier.store(frontier, Ordering::Release);
        }
        drop(dropped_buffers);
        Ok(())
    }

    /// Number of contiguous exact audio frames filled from frame 0.
    #[inline]
    #[must_use]
    pub fn sequential_frontier(&self) -> u64 {
        self.sequential_frontier.load(Ordering::Acquire)
    }

    /// Number of contiguous exact audio frames filled from frame 0 (alias for
    /// [`Self::sequential_frontier`]).
    #[inline]
    #[must_use]
    pub fn filled_frames(&self) -> u64 {
        self.sequential_frontier()
    }

    /// Returns the occupancy state of `block_index` (`Empty` when out of range).
    ///
    /// # Errors
    /// Returns [`AudioCacheError::LockPoisoned`] if the lock is poisoned.
    pub fn block_state(&self, block_index: usize) -> Result<BlockState, AudioCacheError> {
        let inner = self
            .inner
            .read()
            .map_err(|_| AudioCacheError::LockPoisoned)?;
        Ok(inner
            .slots
            .get(block_index)
            .map_or(BlockState::Empty, |s| s.state))
    }

    /// Returns `true` if `block_index` holds either provisional or exact PCM.
    ///
    /// # Errors
    /// Returns [`AudioCacheError::LockPoisoned`] if the lock is poisoned.
    pub fn has_block(&self, block_index: usize) -> Result<bool, AudioCacheError> {
        Ok(self.block_state(block_index)? != BlockState::Empty)
    }

    #[cold]
    #[inline(never)]
    fn has_range_slow(
        &self,
        start_frame: u64,
        frame_count: usize,
    ) -> Result<bool, AudioCacheError> {
        let inner = self
            .inner
            .read()
            .map_err(|_| AudioCacheError::LockPoisoned)?;
        Ok(self.range_is_cached(&inner, start_frame, frame_count))
    }

    /// Returns `true` if every block overlapping `[start_frame, start_frame + frame_count)`
    /// holds decoded PCM (provisional or exact).
    ///
    /// # Errors
    /// Returns [`AudioCacheError::LockPoisoned`] if the lock is poisoned.
    #[inline]
    pub fn has_range(&self, start_frame: u64, frame_count: usize) -> Result<bool, AudioCacheError> {
        if self.inner.is_poisoned() {
            return Err(AudioCacheError::LockPoisoned);
        }
        if frame_count == 0 {
            return Ok(true);
        }
        let total_frames = self.total_frames.load(Ordering::Acquire);
        if start_frame >= total_frames {
            return Ok(false);
        }
        let end_frame = start_frame
            .saturating_add(frame_count as u64)
            .min(total_frames);
        // Lock-free fast path: every block below `sequential_frontier` is Exact and non-empty.
        if end_frame <= self.sequential_frontier.load(Ordering::Acquire) {
            return Ok(true);
        }
        self.has_range_slow(start_frame, frame_count)
    }

    /// Checks for cached PCM without waiting for an in-progress cache write or spill.
    #[inline]
    #[must_use]
    pub fn try_has_range(&self, start_frame: u64, frame_count: usize) -> bool {
        self.inner
            .try_read()
            .is_ok_and(|inner| self.range_is_cached(&inner, start_frame, frame_count))
    }

    #[inline]
    fn slot_frames(&self, slot: &BlockSlot<S>) -> u64 {
        if slot.state == BlockState::Empty {
            return 0;
        }
        if let Some(ref data) = slot.data {
            if data.len() == self.block_samples {
                self.config.block_frames as u64
            } else {
                self.samples_to_frames(data.len()) as u64
            }
        } else if slot.on_disk {
            if slot.spilled_bytes == self.block_bytes {
                self.config.block_frames as u64
            } else {
                self.samples_to_frames(slot.spilled_bytes / S::BYTES) as u64
            }
        } else {
            0
        }
    }

    #[inline]
    fn range_is_cached(&self, inner: &CacheInner<S>, start_frame: u64, frame_count: usize) -> bool {
        if frame_count == 0 {
            return true;
        }
        if start_frame >= inner.total_frames {
            return false;
        }
        let end_frame = start_frame
            .saturating_add(frame_count as u64)
            .min(inner.total_frames);
        let bf = self.config.block_frames as u64;
        let first_block = self.frame_to_block(start_frame);
        let last_block = self.frame_to_block(end_frame - 1);
        let Some(slots) = inner.slots.get(first_block..=last_block) else {
            return false;
        };
        for (offset, slot) in slots.iter().enumerate() {
            let b_idx = first_block + offset;
            let b_start = (b_idx as u64).saturating_mul(bf);
            let need_frames = end_frame.min(b_start.saturating_add(bf)) - b_start;
            if self.slot_frames(slot) < need_frames {
                return false;
            }
        }
        true
    }

    /// Latest PCM write intersecting a range. Spill reads do not change it.
    #[inline]
    pub fn range_revision(&self, start: u64, end: u64) -> Result<u64, AudioCacheError> {
        if start >= end {
            return Ok(0);
        }
        let first = self.frame_to_block(start);
        let last = self.frame_to_block(end - 1);
        let inner = self
            .inner
            .read()
            .map_err(|_| AudioCacheError::LockPoisoned)?;
        if first == last {
            return Ok(inner.slots.get(first).map_or(0, |slot| slot.revision));
        }
        let past_last = last.saturating_add(1).min(inner.slots.len());
        Ok(inner
            .slots
            .get(first..past_last)
            .and_then(|slots| slots.iter().map(|slot| slot.revision).max())
            .unwrap_or(0))
    }

    /// Current RAM bytes occupied by cached PCM blocks.
    ///
    /// # Errors
    /// Returns [`AudioCacheError::LockPoisoned`] if the lock is poisoned.
    pub fn ram_bytes(&self) -> Result<usize, AudioCacheError> {
        Ok(self
            .inner
            .read()
            .map_err(|_| AudioCacheError::LockPoisoned)?
            .ram_bytes)
    }

    /// Estimated metadata overhead in bytes (slot descriptors only, excluding PCM payload).
    #[must_use]
    pub fn metadata_overhead_bytes(&self) -> usize {
        let num_blocks = usize::try_from(
            self.total_frames()
                .div_ceil(self.config.block_frames as u64)
                .max(1),
        )
        .unwrap_or(1);
        num_blocks * std::mem::size_of::<BlockSlot<S>>()
    }

    /// Writes a full or partial exact block of interleaved PCM samples at `block_index`,
    /// enforcing `max_ram_bytes` via LRU eviction (spilling to disk if configured).
    ///
    /// # Errors
    /// Returns [`AudioCacheError`] on lock poisoning or spill I/O failure.
    #[inline]
    pub fn put_block(&self, block_index: usize, samples: Box<[S]>) -> Result<(), AudioCacheError> {
        let _ = self.put_block_with_state(block_index, samples, BlockState::Exact)?;
        Ok(())
    }

    #[cold]
    #[inline(never)]
    fn grow_slots_cold(slots: &mut Vec<BlockSlot<S>>, block_index: usize) {
        slots.resize_with(block_index + 1, BlockSlot::empty);
    }

    #[inline(always)]
    #[allow(clippy::inline_always)]
    fn evict_in_memory_victims(
        &self,
        inner: &mut CacheInner<S>,
        skip: impl Fn(usize) -> bool,
        existing_bytes: usize,
        added_bytes: usize,
    ) -> BudgetOutcome<S> {
        let mut last_evicted = None;
        while inner
            .ram_bytes
            .saturating_sub(existing_bytes)
            .saturating_add(added_bytes)
            > self.config.max_ram_bytes
            && inner.ram_bytes > existing_bytes
        {
            let Some(v_idx) = inner.lru_find_victim(&skip) else {
                if inner.spilling_count > 0
                    && inner
                        .slots
                        .iter()
                        .enumerate()
                        .any(|(i, s)| !skip(i) && s.spilling)
                {
                    return BudgetOutcome::WaitOnSpill;
                }
                return BudgetOutcome::Ready(last_evicted);
            };
            let v_bytes = inner.slots[v_idx]
                .data
                .as_ref()
                .map_or(0, |d| (d.len() * S::BYTES) as u64);
            let max_spill = self.max_spill_bytes.load(Ordering::Acquire);
            let can_spill = self.config.spill_dir.is_some()
                && !self.spill_disabled.load(Ordering::Acquire)
                && !inner.slots[v_idx].on_disk
                && inner.spilled_bytes.saturating_add(v_bytes) <= max_spill;
            if can_spill {
                let mut scratch = std::mem::take(&mut inner.io_scratch);
                if let Some(ref data) = inner.slots[v_idx].data {
                    S::write_le_bytes(data, &mut scratch);
                }
                inner.set_spilling(v_idx, true);
                return BudgetOutcome::NeedSpill(v_idx, inner.slots[v_idx].revision, scratch);
            }
            if let Some(evicted) = self.finish_evict_slot(inner, v_idx) {
                last_evicted = Some(evicted);
            }
        }
        BudgetOutcome::Ready(last_evicted)
    }

    #[inline(always)]
    #[allow(clippy::inline_always)]
    fn finish_evict_slot(&self, inner: &mut CacheInner<S>, idx: usize) -> Option<Box<[S]>> {
        let data = inner.slots[idx].data.take()?;
        inner.lru_unlink(idx);
        *inner.slots[idx].referenced.get_mut() = false;
        let bytes_len = data.len() * S::BYTES;
        inner.ram_bytes = inner.ram_bytes.saturating_sub(bytes_len);

        if !inner.slots[idx].on_disk {
            // Block has no backing spill on disk (RAM-only cache, spill cap reached, or disk-full
            // fallback): once evicted, PCM is gone and must be marked Empty. Lower sequential_frontier
            // before clearing state so lock-free `has_range` never sees a stale frontier.
            if idx <= inner.sequential_frontier_block {
                inner.sequential_frontier_block = idx;
                let bf = self.config.block_frames as u64;
                let frontier = ((inner.sequential_frontier_block as u64).saturating_mul(bf))
                    .min(inner.total_frames);
                self.sequential_frontier.store(frontier, Ordering::Release);
            }
            inner.slots[idx].state = BlockState::Empty;
            inner.slots[idx].spilled_bytes = 0;
        }
        Some(data)
    }

    #[cold]
    #[inline(never)]
    fn write_spill_bytes(&self, idx: usize, bytes: &[u8]) -> Result<(), AudioCacheError> {
        let offset = (idx as u64)
            .checked_mul(self.block_bytes as u64)
            .ok_or(AudioCacheError::InvalidConfig("spill offset overflows u64"))?;
        let mut spill = self
            .spill
            .lock()
            .map_err(|_| AudioCacheError::LockPoisoned)?;
        if let Some(ref hook) = spill.on_io {
            hook();
        }
        #[cfg(test)]
        if spill.fail_spill_write {
            return Err(AudioCacheError::Io(std::io::Error::from(
                std::io::ErrorKind::StorageFull,
            )));
        }
        if spill.file.is_none()
            && let Some(ref dir) = self.config.spill_dir
        {
            std::fs::create_dir_all(dir)?;
            // Windows closes this delete-on-close file even after forced termination.
            let file = tempfile::tempfile_in(dir)?;
            #[cfg(windows)]
            {
                let _ = ffi::try_mark_sparse(&file);
            }
            spill.file = Some(file);
        }
        if let Some(ref mut file) = spill.file {
            #[cfg(unix)]
            {
                file.write_all_at(bytes, offset)?;
            }
            #[cfg(not(unix))]
            {
                file.seek(SeekFrom::Start(offset))?;
                file.write_all(bytes)?;
            }
        }
        Ok(())
    }

    #[cold]
    #[inline(never)]
    fn read_spill_bytes(
        &self,
        idx: usize,
        to_read: usize,
        sample_count: usize,
    ) -> Result<Option<Box<[S]>>, AudioCacheError> {
        let offset = (idx as u64)
            .checked_mul(self.block_bytes as u64)
            .ok_or(AudioCacheError::InvalidConfig("spill offset overflows u64"))?;
        let mut spill = self
            .spill
            .lock()
            .map_err(|_| AudioCacheError::LockPoisoned)?;
        if let Some(ref hook) = spill.on_io {
            hook();
        }
        let SpillStore {
            file, read_scratch, ..
        } = &mut *spill;
        let Some(file) = file.as_mut() else {
            return Ok(None);
        };
        if to_read == 0 {
            return Ok(Some(Vec::new().into_boxed_slice()));
        }
        if read_scratch.len() < to_read {
            read_scratch.resize(to_read, 0);
        }
        #[cfg(unix)]
        {
            file.read_exact_at(&mut read_scratch[..to_read], offset)?;
        }
        #[cfg(not(unix))]
        {
            file.seek(SeekFrom::Start(offset))?;
            file.read_exact(&mut read_scratch[..to_read])?;
        }
        let mut buf = vec![S::default(); sample_count].into_boxed_slice();
        S::read_le_bytes(&read_scratch[..sample_count * S::BYTES], &mut buf);
        Ok(Some(buf))
    }

    fn flush_pending_spill(
        &self,
        v_idx: usize,
        v_rev: u64,
        bytes: Vec<u8>,
    ) -> Result<Option<Box<[S]>>, AudioCacheError> {
        struct SpillResetGuard<'a, S: PcmSample> {
            cache: &'a AudioCache<S>,
            idx: usize,
            active: bool,
        }
        impl<S: PcmSample> Drop for SpillResetGuard<'_, S> {
            fn drop(&mut self) {
                if self.active
                    && let Ok(mut inner) = self.cache.inner.write()
                {
                    inner.set_spilling(self.idx, false);
                }
            }
        }

        let mut guard = SpillResetGuard {
            cache: self,
            idx: v_idx,
            active: true,
        };
        // Perform all disk spill I/O without holding `self.inner`.
        // On disk-full or I/O error, degrade cleanly to RAM eviction (`BlockState::Empty`) instead
        // of aborting background decode.
        let written_bytes = bytes.len();
        let spill_ok = match self.write_spill_bytes(v_idx, &bytes) {
            Ok(()) => true,
            Err(AudioCacheError::LockPoisoned) => return Err(AudioCacheError::LockPoisoned),
            Err(_) => {
                self.spill_disabled.store(true, Ordering::Release);
                false
            }
        };

        let mut evicted: Option<Box<[S]>> = None;
        {
            let mut inner = self
                .inner
                .write()
                .map_err(|_| AudioCacheError::LockPoisoned)?;
            guard.active = false;
            if inner.io_scratch.capacity() < bytes.capacity() {
                inner.io_scratch = bytes;
            }
            if v_idx < inner.slots.len() {
                inner.set_spilling(v_idx, false);
                if inner.slots[v_idx].revision == v_rev {
                    if spill_ok {
                        inner.has_spill_file = true;
                        inner.slots[v_idx].on_disk = true;
                        inner.slots[v_idx].spilled_bytes = written_bytes;
                        inner.spilled_bytes =
                            inner.spilled_bytes.saturating_add(written_bytes as u64);
                        self.spilled_bytes
                            .store(inner.spilled_bytes, Ordering::Release);
                    } else {
                        inner.slots[v_idx].on_disk = false;
                        inner.slots[v_idx].spilled_bytes = 0;
                    }
                    evicted = self.finish_evict_slot(&mut inner, v_idx);
                }
            }
        }
        Ok(evicted)
    }

    fn wait_for_active_spill(&self) -> Result<(), AudioCacheError> {
        drop(
            self.spill
                .lock()
                .map_err(|_| AudioCacheError::LockPoisoned)?,
        );
        thread::yield_now();
        Ok(())
    }

    #[inline(always)]
    #[allow(clippy::inline_always)]
    fn commit_block_write(
        &self,
        inner: &mut CacheInner<S>,
        block_index: usize,
        samples: Box<[S]>,
        state: BlockState,
        existing_bytes: usize,
        added_bytes: usize,
    ) -> Option<Box<[S]>> {
        if block_index >= inner.slots.len() {
            Self::grow_slots_cold(&mut inner.slots, block_index);
        }

        let tick = inner.revision_clock;
        inner.revision_clock = tick.wrapping_add(1);

        let block_frame_len = if samples.len() == self.block_samples {
            self.config.block_frames as u64
        } else {
            self.samples_to_frames(samples.len()) as u64
        };
        let bf = self.config.block_frames as u64;
        let block_end = (block_index as u64)
            .saturating_mul(bf)
            .saturating_add(block_frame_len);
        let total_grew = block_end > inner.total_frames;
        if total_grew {
            inner.total_frames = block_end;
            self.total_frames.store(block_end, Ordering::Release);
        }

        if inner.spilling_count != 0 {
            inner.set_spilling(block_index, false);
        }
        let slot = &mut inner.slots[block_index];
        let replaced_old = slot.data.replace(samples);
        // Invalidate any previously spilled bytes for this slot so newer Exact data cannot be
        // overwritten by a stale Provisional spill on reload.
        if slot.on_disk && slot.spilled_bytes > 0 {
            inner.spilled_bytes = inner
                .spilled_bytes
                .saturating_sub(slot.spilled_bytes as u64);
            self.spilled_bytes
                .store(inner.spilled_bytes, Ordering::Release);
        }
        slot.on_disk = false;
        slot.spilled_bytes = 0;
        slot.state = state;
        slot.revision = tick;
        *slot.referenced.get_mut() = false;
        if existing_bytes != added_bytes {
            inner.ram_bytes = inner.ram_bytes.saturating_sub(existing_bytes) + added_bytes;
        }
        inner.lru_push_back(block_index);

        self.update_sequential_frontier(inner, block_index, state, block_frame_len, total_grew);
        replaced_old
    }

    /// Writes a block with an explicit [`BlockState`].
    ///
    /// - [`BlockState::Exact`] may overwrite [`BlockState::Empty`], [`BlockState::Provisional`],
    ///   or an existing [`BlockState::Exact`] block.
    /// - [`BlockState::Provisional`] never overwrites [`BlockState::Exact`] (returns `Ok(false)`).
    /// - [`BlockState::Empty`] or an empty `samples` slice is a no-op (returns `Ok(false)`).
    /// - Automatically grows the slot table and [`Self::total_frames`] when `block_index` or the
    ///   block's sample count extends beyond the initial header estimate.
    ///
    /// # Errors
    /// Returns [`AudioCacheError`] on invalid sample count, lock poisoning, or spill I/O failure.
    #[inline]
    pub fn put_block_with_state(
        &self,
        block_index: usize,
        samples: Box<[S]>,
        state: BlockState,
    ) -> Result<bool, AudioCacheError> {
        if state == BlockState::Empty || samples.is_empty() {
            return Ok(false);
        }
        if block_index >= LRU_NONE as usize {
            return Err(AudioCacheError::InvalidConfig(
                "block_index exceeds maximum block index",
            ));
        }
        if samples.len() > self.block_samples {
            return Err(AudioCacheError::InvalidConfig(
                "block sample count exceeds block_frames * channels",
            ));
        }
        if !self.samples_aligned_to_channels(samples.len()) {
            return Err(AudioCacheError::InvalidConfig(
                "block sample count must be a multiple of channels",
            ));
        }

        // Hold replaced/evicted buffers to drop after releasing the write lock so `munmap`/free
        // does not stall concurrent readers.
        let added_bytes = samples.len() * S::BYTES;
        let replaced_old: Option<Box<[S]>>;
        let mut last_evicted: Option<Box<[S]>> = None;
        loop {
            let mut wait_on_spill = false;
            let pending_spill = {
                let mut inner = self
                    .inner
                    .write()
                    .map_err(|_| AudioCacheError::LockPoisoned)?;

                if state == BlockState::Provisional
                    && block_index < inner.slots.len()
                    && inner.slots[block_index].state == BlockState::Exact
                {
                    return Ok(false);
                }

                let existing_bytes = inner
                    .slots
                    .get(block_index)
                    .and_then(|s| s.data.as_ref())
                    .map_or(0, |old| old.len() * S::BYTES);
                if added_bytes > existing_bytes
                    && inner
                        .ram_bytes
                        .saturating_sub(existing_bytes)
                        .saturating_add(added_bytes)
                        > self.config.max_ram_bytes
                {
                    match self.evict_in_memory_victims(
                        &mut inner,
                        |idx| idx == block_index,
                        existing_bytes,
                        added_bytes,
                    ) {
                        BudgetOutcome::NeedSpill(v_idx, v_rev, scratch) => {
                            Some((v_idx, v_rev, scratch))
                        }
                        BudgetOutcome::WaitOnSpill => {
                            wait_on_spill = true;
                            None
                        }
                        BudgetOutcome::Ready(evicted) => {
                            if evicted.is_some() {
                                last_evicted = evicted;
                            }
                            replaced_old = self.commit_block_write(
                                &mut inner,
                                block_index,
                                samples,
                                state,
                                existing_bytes,
                                added_bytes,
                            );
                            break;
                        }
                    }
                } else {
                    replaced_old = self.commit_block_write(
                        &mut inner,
                        block_index,
                        samples,
                        state,
                        existing_bytes,
                        added_bytes,
                    );
                    break;
                }
            };
            if let Some((v_idx, v_rev, bytes)) = pending_spill {
                last_evicted = self.flush_pending_spill(v_idx, v_rev, bytes)?;
            } else if wait_on_spill {
                self.wait_for_active_spill()?;
            }
        }
        drop(replaced_old);
        drop(last_evicted);
        Ok(true)
    }

    #[inline]
    fn update_sequential_frontier(
        &self,
        inner: &mut CacheInner<S>,
        block_index: usize,
        state: BlockState,
        block_frame_len: u64,
        total_grew: bool,
    ) {
        let bf = self.config.block_frames as u64;
        if state == BlockState::Exact
            && block_frame_len < bf
            && block_index < inner.sequential_frontier_block
        {
            inner.sequential_frontier_block = block_index;
        }
        if (state == BlockState::Exact && block_index <= inner.sequential_frontier_block)
            || total_grew
        {
            while inner
                .slots
                .get(inner.sequential_frontier_block)
                .is_some_and(|s| s.state == BlockState::Exact && self.slot_frames(s) >= bf)
            {
                inner.sequential_frontier_block += 1;
            }
            let full_end = (inner.sequential_frontier_block as u64).saturating_mul(bf);
            let tail_exact = inner
                .slots
                .get(inner.sequential_frontier_block)
                .filter(|s| s.state == BlockState::Exact)
                .map_or(0, |s| self.slot_frames(s));
            let frontier = full_end.saturating_add(tail_exact).min(inner.total_frames);
            self.sequential_frontier.store(frontier, Ordering::Release);
        }
    }

    #[inline(always)]
    #[allow(clippy::inline_always)]
    fn copy_slot_slice(
        slot: Option<&BlockSlot<S>>,
        src_start: usize,
        dst: &mut [S],
        mark_referenced: bool,
    ) {
        if let Some(slot) = slot
            && let Some(ref data) = slot.data
        {
            if mark_referenced && !slot.referenced.load(Ordering::Relaxed) {
                slot.referenced.store(true, Ordering::Relaxed);
            }
            if let Some(end) = src_start.checked_add(dst.len())
                && end <= data.len()
            {
                dst.copy_from_slice(&data[src_start..end]);
                return;
            }
            let src_end = src_start.saturating_add(dst.len()).min(data.len());
            if src_start < src_end {
                let copy_len = src_end - src_start;
                dst[..copy_len].copy_from_slice(&data[src_start..src_end]);
                dst[copy_len..].fill(S::default());
            } else {
                dst.fill(S::default());
            }
        } else {
            dst.fill(S::default());
        }
    }

    #[cold]
    #[inline(never)]
    fn reload_single_spilled_block(
        &self,
        pinned: &std::ops::RangeInclusive<usize>,
        b: usize,
        rev: u64,
        to_read: usize,
        sample_count: usize,
    ) -> Result<(), AudioCacheError> {
        let buf = match self.read_spill_bytes(b, to_read, sample_count) {
            Ok(Some(buf)) => buf,
            Ok(None) => return Ok(()),
            Err(AudioCacheError::Io(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                let inner = self
                    .inner
                    .read()
                    .map_err(|_| AudioCacheError::LockPoisoned)?;
                if inner.slots.get(b).is_some_and(|s| s.revision != rev) {
                    return Ok(());
                }
                return Err(AudioCacheError::Io(e));
            }
            Err(e) => return Err(e),
        };

        loop {
            let mut wait_on_spill = false;
            let pending_spill = {
                let mut inner = self
                    .inner
                    .write()
                    .map_err(|_| AudioCacheError::LockPoisoned)?;
                if b >= inner.slots.len()
                    || inner.slots[b].revision != rev
                    || inner.slots[b].data.is_some()
                    || !inner.slots[b].on_disk
                {
                    break;
                }
                let over_budget = inner.ram_bytes.saturating_add(to_read)
                    > self.config.max_ram_bytes
                    && inner.ram_bytes > 0;
                if over_budget {
                    match self.evict_in_memory_victims(
                        &mut inner,
                        |i| pinned.contains(&i),
                        0,
                        to_read,
                    ) {
                        BudgetOutcome::NeedSpill(v_idx, v_rev, scratch) => {
                            Some((v_idx, v_rev, scratch))
                        }
                        BudgetOutcome::WaitOnSpill => {
                            wait_on_spill = true;
                            None
                        }
                        BudgetOutcome::Ready(_evicted) => {
                            inner.ram_bytes += buf.len() * S::BYTES;
                            inner.slots[b].data = Some(buf);
                            *inner.slots[b].referenced.get_mut() = false;
                            inner.lru_push_back(b);
                            break;
                        }
                    }
                } else {
                    inner.ram_bytes += buf.len() * S::BYTES;
                    inner.slots[b].data = Some(buf);
                    *inner.slots[b].referenced.get_mut() = false;
                    inner.lru_push_back(b);
                    break;
                }
            };
            if let Some((v_idx, v_rev, bytes)) = pending_spill {
                let _ = self.flush_pending_spill(v_idx, v_rev, bytes)?;
            } else if wait_on_spill {
                self.wait_for_active_spill()?;
            }
        }
        Ok(())
    }

    #[cold]
    #[inline(never)]
    fn read_frames_reload_slow(
        &self,
        start_frame: u64,
        avail: usize,
        first_block: usize,
        last_block: usize,
        out: &mut [S],
    ) -> Result<usize, AudioCacheError> {
        let pinned = first_block..=last_block;
        loop {
            let reload_target = {
                let inner = self
                    .inner
                    .read()
                    .map_err(|_| AudioCacheError::LockPoisoned)?;
                let mut found = None;
                for b in first_block..=last_block {
                    if let Some(slot) = inner.slots.get(b)
                        && slot.data.is_none()
                        && slot.on_disk
                    {
                        let to_read = slot.spilled_bytes.min(self.block_bytes);
                        let sample_count = (to_read / S::BYTES).min(self.block_samples);
                        found = Some((b, slot.revision, to_read, sample_count));
                        break;
                    }
                }
                found
            };

            if let Some((b, rev, to_read, sample_count)) = reload_target {
                self.reload_single_spilled_block(&pinned, b, rev, to_read, sample_count)?;
                continue;
            }

            let mut inner = self
                .inner
                .write()
                .map_err(|_| AudioCacheError::LockPoisoned)?;
            let mut still_needs_reload = false;
            for b in first_block..=last_block {
                if let Some(slot) = inner.slots.get(b)
                    && slot.data.is_none()
                    && slot.on_disk
                {
                    still_needs_reload = true;
                    break;
                }
            }
            if still_needs_reload {
                continue;
            }
            for b in first_block..=last_block {
                if inner.slots.get(b).is_some_and(|s| s.data.is_some()) {
                    inner.lru_push_back(b);
                }
            }
            let ch = usize::from(self.config.channels);
            if first_block == last_block {
                let in_block = self.frame_in_block(start_frame);
                Self::copy_slot_slice(
                    inner.slots.get(first_block),
                    in_block * ch,
                    &mut out[..avail * ch],
                    false,
                );
            } else {
                self.copy_range_from_slots(
                    &inner.slots,
                    start_frame,
                    first_block,
                    avail,
                    out,
                    false,
                );
            }
            return Ok(avail);
        }
    }

    /// Sample-accurate read of interleaved frames starting at `start_frame` into caller's `out`
    /// buffer (`out.len()` must be a multiple of `channels`). Zero heap allocations on hot RAM
    /// hits!
    ///
    /// Returns the number of frames written into `out`.
    ///
    /// # Errors
    /// Returns [`AudioCacheError`] on lock poisoning or disk-spill read failure.
    #[inline]
    pub fn read_frames(&self, start_frame: u64, out: &mut [S]) -> Result<usize, AudioCacheError> {
        let req_frames = self.samples_to_frames(out.len());
        let total_frames = self.total_frames.load(Ordering::Acquire);
        if req_frames == 0 || start_frame >= total_frames {
            return Ok(0);
        }
        let avail = usize::try_from(total_frames - start_frame)
            .unwrap_or(req_frames)
            .min(req_frames);
        let avail_samples = self.frames_to_samples(avail);
        let last_frame = start_frame + avail as u64 - 1;
        let first_block = self.frame_to_block(start_frame);
        let last_block = self.frame_to_block(last_frame);

        // Fast path: shared read lock when no requested block needs a disk-spill reload.
        // Empty (!on_disk) blocks are zero-filled directly under the read lock without blocking
        // concurrent readers.
        {
            let inner = self
                .inner
                .read()
                .map_err(|_| AudioCacheError::LockPoisoned)?;
            if first_block == last_block {
                match inner.slots.get(first_block) {
                    Some(slot) if slot.data.is_some() => {
                        let in_samples = self.frames_to_samples(self.frame_in_block(start_frame));
                        Self::copy_slot_slice(
                            Some(slot),
                            in_samples,
                            &mut out[..avail_samples],
                            true,
                        );
                        return Ok(avail);
                    }
                    Some(slot) if slot.on_disk => {}
                    _ => {
                        out[..avail_samples].fill(S::default());
                        return Ok(avail);
                    }
                }
            } else if first_block + 1 == last_block {
                let s0 = inner.slots.get(first_block);
                let s1 = inner.slots.get(last_block);
                let in_block = self.frame_in_block(start_frame);
                let first_take = self.config.block_frames - in_block;
                let in_samples = self.frames_to_samples(in_block);
                let split = self.frames_to_samples(first_take);
                if let (Some(sl0), Some(sl1)) = (s0, s1)
                    && let (Some(d0), Some(d1)) = (&sl0.data, &sl1.data)
                {
                    let rem = avail_samples - split;
                    if in_samples + split <= d0.len() && rem <= d1.len() {
                        if !sl0.referenced.load(Ordering::Relaxed) {
                            sl0.referenced.store(true, Ordering::Relaxed);
                        }
                        if !sl1.referenced.load(Ordering::Relaxed) {
                            sl1.referenced.store(true, Ordering::Relaxed);
                        }
                        out[..split].copy_from_slice(&d0[in_samples..in_samples + split]);
                        out[split..avail_samples].copy_from_slice(&d1[..rem]);
                        return Ok(avail);
                    }
                }
                let needs_reload = s0.is_some_and(|s| s.data.is_none() && s.on_disk)
                    || s1.is_some_and(|s| s.data.is_none() && s.on_disk);
                if !needs_reload {
                    Self::copy_slot_slice(s0, in_samples, &mut out[..split], true);
                    Self::copy_slot_slice(s1, 0, &mut out[split..avail_samples], true);
                    return Ok(avail);
                }
            } else {
                let needs_reload = (first_block..=last_block).any(|b| {
                    inner
                        .slots
                        .get(b)
                        .is_some_and(|s| s.data.is_none() && s.on_disk)
                });
                if !needs_reload {
                    self.copy_range_from_slots(
                        &inner.slots,
                        start_frame,
                        first_block,
                        avail,
                        out,
                        true,
                    );
                    return Ok(avail);
                }
            }
        }

        // Slow path: reload any spilled blocks from disk under write lock.
        self.read_frames_reload_slow(start_frame, avail, first_block, last_block, out)
    }

    #[inline]
    fn slot_valid_frames(&self, slot: &BlockSlot<S>) -> usize {
        if slot.state == BlockState::Empty {
            return 0;
        }
        if let Some(ref data) = slot.data {
            self.samples_to_frames(data.len())
                .min(self.config.block_frames)
        } else if slot.on_disk {
            let frame_bytes = S::BYTES.saturating_mul(usize::from(self.config.channels).max(1));
            let spilled_frames = slot.spilled_bytes.checked_div(frame_bytes).unwrap_or(0);
            spilled_frames.min(self.config.block_frames)
        } else {
            0
        }
    }

    fn contiguous_cached_prefix(
        &self,
        slots: &[BlockSlot<S>],
        start_frame: u64,
        max_frames: usize,
    ) -> (usize, Option<(usize, u64, usize, usize)>) {
        let mut cached = 0usize;
        let mut b = self.frame_to_block(start_frame);
        let mut in_block = self.frame_in_block(start_frame);
        let mut first_reload = None;
        while cached < max_frames {
            let Some(slot) = slots.get(b) else {
                break;
            };
            let valid = self.slot_valid_frames(slot);
            if valid <= in_block {
                break;
            }
            let want_here = (self.config.block_frames - in_block).min(max_frames - cached);
            let avail_here = valid - in_block;
            let take = want_here.min(avail_here);
            if first_reload.is_none() && slot.data.is_none() && slot.on_disk {
                let to_read = slot.spilled_bytes.min(self.block_bytes);
                let sample_count = (to_read / S::BYTES).min(self.block_samples);
                first_reload = Some((b, slot.revision, to_read, sample_count));
            }
            cached += take;
            if take < want_here {
                break;
            }
            b += 1;
            in_block = 0;
        }
        (cached, first_reload)
    }

    #[cold]
    #[inline(never)]
    fn read_cached_frames_reload_slow(
        &self,
        start_frame: u64,
        avail: usize,
        out: &mut [S],
    ) -> Result<usize, AudioCacheError> {
        let first_block = self.frame_to_block(start_frame);
        loop {
            let (cached_avail, reload_target) = {
                let inner = self
                    .inner
                    .read()
                    .map_err(|_| AudioCacheError::LockPoisoned)?;
                self.contiguous_cached_prefix(&inner.slots, start_frame, avail)
            };
            if cached_avail == 0 {
                return Ok(0);
            }
            let last_block = self.frame_to_block(start_frame + cached_avail as u64 - 1);
            let pinned = first_block..=last_block;
            if let Some((b, rev, to_read, sample_count)) = reload_target {
                self.reload_single_spilled_block(&pinned, b, rev, to_read, sample_count)?;
                continue;
            }

            let mut inner = self
                .inner
                .write()
                .map_err(|_| AudioCacheError::LockPoisoned)?;
            let (verified_avail, still_needs_reload) =
                self.contiguous_cached_prefix(&inner.slots, start_frame, avail);
            if still_needs_reload.is_some() {
                continue;
            }
            if verified_avail == 0 {
                return Ok(0);
            }
            let verified_last = self.frame_to_block(start_frame + verified_avail as u64 - 1);
            for b in first_block..=verified_last {
                if inner.slots.get(b).is_some_and(|s| s.data.is_some()) {
                    inner.lru_push_back(b);
                }
            }
            let ch = usize::from(self.config.channels);
            if first_block == verified_last {
                let in_block = self.frame_in_block(start_frame);
                Self::copy_slot_slice(
                    inner.slots.get(first_block),
                    in_block * ch,
                    &mut out[..verified_avail * ch],
                    false,
                );
            } else {
                self.copy_range_from_slots(
                    &inner.slots,
                    start_frame,
                    first_block,
                    verified_avail,
                    out,
                    false,
                );
            }
            return Ok(verified_avail);
        }
    }

    /// Reads only genuinely cached contiguous PCM frames (`Exact` or `Provisional`) starting at
    /// `start_frame`, stopping at the first uncached (`BlockState::Empty`) frame instead of
    /// zero-filling gaps. Preserves genuine decoded silence stored in cached blocks.
    ///
    /// # Errors
    /// Returns [`AudioCacheError`] on lock poisoning or disk-spill reload failure.
    #[inline]
    pub fn read_cached_frames(
        &self,
        start_frame: u64,
        out: &mut [S],
    ) -> Result<usize, AudioCacheError> {
        let req_frames = self.samples_to_frames(out.len());
        let total_frames = self.total_frames.load(Ordering::Acquire);
        if req_frames == 0 || start_frame >= total_frames {
            return Ok(0);
        }
        let avail = usize::try_from(total_frames - start_frame)
            .unwrap_or(req_frames)
            .min(req_frames);

        {
            let inner = self
                .inner
                .read()
                .map_err(|_| AudioCacheError::LockPoisoned)?;
            let (cached_avail, reload_target) =
                self.contiguous_cached_prefix(&inner.slots, start_frame, avail);
            if cached_avail == 0 {
                return Ok(0);
            }
            if reload_target.is_none() {
                let cached_samples = self.frames_to_samples(cached_avail);
                let first_block = self.frame_to_block(start_frame);
                let last_block = self.frame_to_block(start_frame + cached_avail as u64 - 1);
                if first_block == last_block {
                    let in_samples = self.frames_to_samples(self.frame_in_block(start_frame));
                    Self::copy_slot_slice(
                        inner.slots.get(first_block),
                        in_samples,
                        &mut out[..cached_samples],
                        true,
                    );
                } else {
                    self.copy_range_from_slots(
                        &inner.slots,
                        start_frame,
                        first_block,
                        cached_avail,
                        out,
                        true,
                    );
                }
                return Ok(cached_avail);
            }
        }

        self.read_cached_frames_reload_slow(start_frame, avail, out)
    }

    fn copy_range_from_slots(
        &self,
        slots: &[BlockSlot<S>],
        start_frame: u64,
        first_block: usize,
        total_frames: usize,
        out: &mut [S],
        mark_referenced: bool,
    ) {
        let ch = usize::from(self.config.channels);
        let bf = self.config.block_frames;
        let mut b_idx = first_block;
        let mut in_block = self.frame_in_block(start_frame);
        let mut written = 0usize;
        while written < total_frames {
            let take = (bf - in_block).min(total_frames - written);
            let dst = &mut out[written * ch..(written + take) * ch];
            Self::copy_slot_slice(slots.get(b_idx), in_block * ch, dst, mark_referenced);
            written += take;
            b_idx += 1;
            in_block = 0;
        }
    }
}

/// Spawns a background fill worker feeding blocks from `producer(block_index)` into `cache`
/// with cooperative cancellation and progress callback `on_progress(filled_frames, total_frames)`.
///
/// Decoding stops only when `producer` returns `Ok(None)`, an error (`Err`), or `cancel` is set,
/// so underestimated container header durations continue decoding past the initial estimate.
pub fn spawn_background_fill<S, F, P>(
    cache: Arc<AudioCache<S>>,
    mut producer: F,
    cancel: Arc<AtomicBool>,
    mut on_progress: P,
) -> JoinHandle<Result<(), AudioCacheError>>
where
    S: PcmSample,
    F: FnMut(usize) -> Result<Option<Box<[S]>>, String> + Send + 'static,
    P: FnMut(u64, u64) + Send + 'static,
{
    thread::spawn(move || {
        let mut b_idx = 0usize;
        loop {
            if cancel.load(Ordering::Acquire) {
                break;
            }
            match producer(b_idx) {
                Ok(Some(block)) => {
                    cache.put_block(b_idx, block)?;
                    on_progress(cache.filled_frames(), cache.total_frames());
                    b_idx += 1;
                }
                Ok(None) => break,
                Err(msg) => return Err(AudioCacheError::Producer(msg)),
            }
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn sample_accurate_reads_lru_eviction_disk_spill_and_background_fill() {
        let dir = tempdir().expect("tmp");
        let mut cfg = AudioCacheConfig::new(48_000, 2, 65_536 * 3, 256 * 1024); // budget = 1 block!
        cfg.spill_dir = Some(dir.path().to_path_buf());
        let cache = Arc::new(AudioCache::<i16>::new(cfg).expect("cache"));

        let cancel = Arc::new(AtomicBool::new(false));
        let handle = spawn_background_fill(
            Arc::clone(&cache),
            move |b_idx| {
                if b_idx >= 3 {
                    return Ok(None);
                }
                #[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)]
                let val = (b_idx as i16 + 1) * 100;
                Ok(Some(vec![val; 65_536 * 2].into_boxed_slice()))
            },
            cancel,
            |_, _| {},
        );
        handle.join().expect("join").expect("fill");
        assert_eq!(cache.filled_frames(), 65_536 * 3);

        // Cross-block read spanning end of block 0 (spilled to disk) and start of block 1
        let mut buf = vec![0i16; 4 * 2];
        let n = cache.read_frames(65_534, &mut buf).expect("read");
        assert_eq!(n, 4);
        assert_eq!(&buf[0..4], &[100, 100, 100, 100]);
        assert_eq!(&buf[4..8], &[200, 200, 200, 200]);

        // Overhead check for 24-min 48 kHz stereo (< 1%)
        let ep_frames = 24 * 60 * 48_000u64;
        let ep_bytes = usize::try_from(ep_frames * 4).unwrap_or(1);
        let ep_cache =
            AudioCache::<i16>::new(AudioCacheConfig::new(48_000, 2, ep_frames, ep_bytes))
                .expect("ep");
        assert!(ep_cache.metadata_overhead_bytes() * 100 < ep_bytes);
    }

    #[test]
    fn play_start_cache_probe_skips_an_in_progress_write() {
        let cfg = AudioCacheConfig::new(48_000, 1, 65_536, 1024 * 1024);
        let cache = AudioCache::<i16>::new(cfg).expect("cache");
        cache
            .put_block(0, vec![1; 65_536].into_boxed_slice())
            .expect("PCM");
        let guard = cache.inner.write().expect("simulated spill");
        assert!(!cache.try_has_range(0, 1));
        drop(guard);
        assert!(cache.try_has_range(0, 1));
    }

    #[test]
    fn sparse_provisional_exact_frontier_and_dynamic_growth() {
        let cfg = AudioCacheConfig::new(48_000, 1, 65_536 * 2, 16 * 1024 * 1024);
        let cache = AudioCache::<i16>::new(cfg).expect("cache");

        // Writing block 1 provisionally must not advance sequential_frontier past 0.
        assert!(
            cache
                .put_block_with_state(
                    1,
                    vec![11; 65_536].into_boxed_slice(),
                    BlockState::Provisional,
                )
                .expect("put prov")
        );
        assert_eq!(cache.sequential_frontier(), 0);
        assert_eq!(cache.filled_frames(), 0);
        assert_eq!(cache.block_state(0).expect("s0"), BlockState::Empty);
        assert_eq!(cache.block_state(1).expect("s1"), BlockState::Provisional);
        assert!(!cache.has_block(0).expect("h0"));
        assert!(cache.has_block(1).expect("h1"));
        assert!(!cache.has_range(0, 65_536 * 2).expect("r02"));
        assert!(cache.has_range(65_536, 1_024).expect("r1"));

        // Exact overwrites Provisional, and block 0 + block 1 Exact advances frontier to 2 blocks.
        assert!(
            cache
                .put_block_with_state(1, vec![22; 65_536].into_boxed_slice(), BlockState::Exact)
                .expect("put exact 1")
        );
        // Provisional must never overwrite Exact.
        assert!(
            !cache
                .put_block_with_state(
                    1,
                    vec![99; 65_536].into_boxed_slice(),
                    BlockState::Provisional,
                )
                .expect("prov rejected")
        );
        assert_eq!(cache.block_state(1).expect("s1e"), BlockState::Exact);
        let mut out = [0i16; 4];
        assert_eq!(cache.read_frames(65_536, &mut out).expect("read"), 4);
        assert_eq!(out, [22; 4]);

        // Filling block 0 advances frontier across both block 0 and block 1.
        assert!(
            cache
                .put_block_with_state(0, vec![10; 65_536].into_boxed_slice(), BlockState::Exact)
                .expect("put exact 0")
        );
        assert_eq!(cache.sequential_frontier(), 65_536 * 2);
        assert!(cache.has_range(0, 65_536 * 2).expect("full range"));

        // Writing block 2 beyond initial total_frames grows total_frames and is readable.
        assert!(
            cache
                .put_block_with_state(2, vec![33; 1_000].into_boxed_slice(), BlockState::Exact)
                .expect("grow block 2")
        );
        assert_eq!(cache.total_frames(), 65_536 * 2 + 1_000);
        assert_eq!(cache.sequential_frontier(), 65_536 * 2 + 1_000);
        assert_eq!(
            cache.read_frames(65_536 * 2, &mut out).expect("read grown"),
            4
        );
        assert_eq!(out, [33; 4]);
    }

    #[test]
    fn concurrent_caches_use_distinct_spill_files() {
        let dir = tempdir().expect("tmp");
        let mut cfg1 = AudioCacheConfig::new(48_000, 1, 65_536 * 2, 65_536 * 2);
        cfg1.spill_dir = Some(dir.path().to_path_buf());
        let cfg2 = cfg1.clone();
        let c1 = AudioCache::<i16>::new(cfg1).expect("c1");
        let c2 = AudioCache::<i16>::new(cfg2).expect("c2");

        c1.put_block(0, vec![1; 65_536].into_boxed_slice())
            .expect("c1 b0");
        c1.put_block(1, vec![2; 65_536].into_boxed_slice())
            .expect("c1 b1");
        c2.put_block(0, vec![7; 65_536].into_boxed_slice())
            .expect("c2 b0");
        c2.put_block(1, vec![8; 65_536].into_boxed_slice())
            .expect("c2 b1");

        // Dropping c1 must not delete or corrupt c2's spilled block 0.
        drop(c1);
        let mut out = [0i16; 4];
        assert_eq!(c2.read_frames(0, &mut out).expect("c2 read"), 4);
        assert_eq!(out, [7; 4]);
    }

    #[cfg(windows)]
    #[test]
    fn windows_closes_audio_spill_after_process_kill() {
        use std::time::{Duration, Instant};
        if let Some(root) = std::env::var_os("HLOUIS_SPILL_TEST") {
            let root = PathBuf::from(root);
            let mut cfg = AudioCacheConfig::new(48_000, 1, 65_536 * 2, 65_536 * 2);
            cfg.spill_dir = Some(root.join("spill"));
            let cache = AudioCache::<i16>::new(cfg).unwrap();
            cache
                .put_block(0, vec![1; 65_536].into_boxed_slice())
                .unwrap();
            cache
                .put_block(1, vec![2; 65_536].into_boxed_slice())
                .unwrap();
            std::fs::write(root.join("ready"), b"held").unwrap();
            std::thread::sleep(Duration::from_secs(20));
            return;
        }
        let dir = tempdir().unwrap();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "tests::windows_closes_audio_spill_after_process_kill",
            ])
            .env("HLOUIS_SPILL_TEST", dir.path())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !dir.path().join("ready").exists() {
            assert!(Instant::now() < deadline, "spill process did not start");
            std::thread::sleep(Duration::from_millis(10));
        }
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(
            dir.path()
                .join("spill")
                .read_dir()
                .unwrap()
                .next()
                .is_none()
        );
    }

    #[test]
    fn ram_only_eviction_resets_block_state_and_frontier() {
        // Budget = 1 block, no spill_dir.
        let cfg = AudioCacheConfig::new(48_000, 1, 65_536 * 2, 65_536 * 2);
        let cache = AudioCache::<i16>::new(cfg).expect("cache");
        cache
            .put_block(0, vec![11; 65_536].into_boxed_slice())
            .expect("b0");
        assert_eq!(cache.block_state(0).expect("s0"), BlockState::Exact);
        assert_eq!(cache.sequential_frontier(), 65_536);

        // Putting block 1 evicts block 0 with no disk spill: block 0 must become Empty.
        cache
            .put_block(1, vec![22; 65_536].into_boxed_slice())
            .expect("b1");
        assert_eq!(cache.block_state(0).expect("s0 evicted"), BlockState::Empty);
        assert!(!cache.has_block(0).expect("h0 evicted"));
        assert!(!cache.has_range(0, 65_536).expect("r0 evicted"));
        assert_eq!(cache.sequential_frontier(), 0);
        // Provisional re-fill of evicted block 0 must succeed now that its data is gone.
        assert!(
            cache
                .put_block_with_state(
                    0,
                    vec![33; 65_536].into_boxed_slice(),
                    BlockState::Provisional,
                )
                .expect("refill prov")
        );
    }

    #[test]
    fn reload_slot_enforces_ram_budget_and_preserves_partial_block_len() {
        let dir = tempdir().expect("tmp");
        let block_bytes = 65_536 * 2;
        let mut cfg = AudioCacheConfig::new(48_000, 1, 65_536 * 3, block_bytes);
        cfg.spill_dir = Some(dir.path().to_path_buf());
        let cache = AudioCache::<i16>::new(cfg).expect("cache");

        cache
            .put_block(0, vec![10; 65_536].into_boxed_slice())
            .expect("b0");
        cache
            .put_block(1, vec![20; 65_536].into_boxed_slice())
            .expect("b1");
        // Partial block 2 (only 128 samples).
        cache
            .put_block(2, vec![30; 128].into_boxed_slice())
            .expect("b2");
        assert!(cache.ram_bytes().expect("ram") <= block_bytes);

        // Reloading block 0 then block 1 must keep RAM within budget.
        let mut out = [0i16; 4];
        assert_eq!(cache.read_frames(0, &mut out).expect("read b0"), 4);
        assert_eq!(out, [10; 4]);
        assert!(cache.ram_bytes().expect("ram after b0") <= block_bytes);

        assert_eq!(cache.read_frames(65_536, &mut out).expect("read b1"), 4);
        assert_eq!(out, [20; 4]);
        assert!(cache.ram_bytes().expect("ram after b1") <= block_bytes);

        // Reloading partial block 2 must preserve its 128-sample payload and stay within budget.
        assert_eq!(cache.read_frames(65_536 * 2, &mut out).expect("read b2"), 4);
        assert_eq!(out, [30; 4]);
        assert_eq!(cache.ram_bytes().expect("ram after b2"), 128 * 2);
    }

    #[test]
    fn intrusive_lru_evicts_oldest_and_respects_pinned_and_min_one_block() {
        let dir = tempdir().expect("tmp");
        let block_frames = 256usize;
        let block_bytes = block_frames * 2;
        // Budget fits 2 blocks; test eviction order + pinned reload spanning 2 blocks.
        let mut cfg = AudioCacheConfig::new(48_000, 1, (block_frames * 6) as u64, block_bytes * 2);
        cfg.block_frames = block_frames;
        cfg.spill_dir = Some(dir.path().to_path_buf());
        let cache = AudioCache::<i16>::new(cfg).expect("cache");

        for b in 0..4usize {
            cache
                .put_block(
                    b,
                    vec![i16::try_from(b + 1).expect("v"); block_frames].into_boxed_slice(),
                )
                .expect("put");
        }
        // Blocks 2 and 3 are newest -> still in RAM; 0 and 1 were evicted to disk.
        assert_eq!(cache.ram_bytes().expect("ram"), block_bytes * 2);

        // Cross-block read spanning spilled blocks 0 and 1 (8 frames of b0 + 8 frames of b1)
        // pins both: neither may evict the other during reload.
        let mut span = vec![0i16; 16];
        let n = cache
            .read_frames((block_frames - 8) as u64, &mut span)
            .expect("cross-block read");
        assert_eq!(n, 16);
        assert!(span[..8].iter().all(|&s| s == 1));
        assert!(span[8..16].iter().all(|&s| s == 2));
        assert_eq!(
            cache.ram_bytes().expect("ram after reload"),
            block_bytes * 2
        );

        // Tiny budget (< 1 block): keep-at-least-1-block rule still allows storing the newest block.
        let mut tiny_cfg = AudioCacheConfig::new(48_000, 1, (block_frames * 2) as u64, 64);
        tiny_cfg.block_frames = block_frames;
        let tiny = AudioCache::<i16>::new(tiny_cfg).expect("tiny");
        tiny.put_block(0, vec![9; block_frames].into_boxed_slice())
            .expect("tiny b0");
        tiny.put_block(1, vec![10; block_frames].into_boxed_slice())
            .expect("tiny b1");
        assert_eq!(tiny.block_state(0).expect("s0"), BlockState::Empty);
        assert_eq!(tiny.block_state(1).expect("s1"), BlockState::Exact);
        assert_eq!(tiny.ram_bytes().expect("tiny ram"), block_bytes);
        let mut out = [0i16; 4];
        assert_eq!(
            tiny.read_frames(block_frames as u64, &mut out)
                .expect("read"),
            4
        );
        assert_eq!(out, [10; 4]);
    }

    #[test]
    fn new_rejects_overflowing_block_frames() {
        let cfg = AudioCacheConfig {
            sample_rate: 48_000,
            channels: 2,
            total_frames: 100,
            block_frames: usize::MAX / 2,
            max_ram_bytes: 1024,
            spill_dir: None,
        };
        assert!(matches!(
            AudioCache::<i16>::new(cfg),
            Err(AudioCacheError::InvalidConfig(_))
        ));
    }

    #[test]
    fn put_block_rejects_oversized_samples_without_corrupting_spill() {
        let dir = tempdir().expect("tmp");
        let mut cfg = AudioCacheConfig::new(48_000, 1, 256, 256);
        cfg.block_frames = 128;
        cfg.spill_dir = Some(dir.path().to_path_buf());
        let cache = AudioCache::<i16>::new(cfg).expect("cache");
        cache
            .put_block(1, vec![20i16; 128].into_boxed_slice())
            .expect("b1");
        assert!(matches!(
            cache.put_block(0, vec![10i16; 200].into_boxed_slice()),
            Err(AudioCacheError::InvalidConfig(_))
        ));
        let mut out = [0i16; 16];
        assert_eq!(cache.read_frames(128, &mut out).expect("read"), 16);
        assert!(out.iter().all(|&s| s == 20));
    }

    #[test]
    fn range_revision_empty_mid_block_and_metadata_growth() {
        let mut cfg = AudioCacheConfig::new(48_000, 1, 100, 65_536);
        cfg.block_frames = 100;
        let cache = AudioCache::<i16>::new(cfg).expect("cache");
        cache
            .put_block(0, vec![1i16; 100].into_boxed_slice())
            .expect("b0");
        assert_eq!(cache.range_revision(10, 10).expect("empty"), 0);
        assert_eq!(cache.range_revision(50, 10).expect("inverted"), 0);
        let initial_meta = cache.metadata_overhead_bytes();
        cache
            .put_block(10, vec![2i16; 100].into_boxed_slice())
            .expect("b10");
        assert!(cache.metadata_overhead_bytes() > initial_meta);
    }

    #[test]
    fn background_fill_progress_tracks_current_total_frames() {
        let mut cfg = AudioCacheConfig::new(48_000, 1, 0, 65_536);
        cfg.block_frames = 100;
        let cache = Arc::new(AudioCache::<i16>::new(cfg).expect("cache"));
        let cancel = Arc::new(AtomicBool::new(false));
        let saw_progress = Arc::new(AtomicBool::new(false));
        let saw_progress_cb = Arc::clone(&saw_progress);
        let handle = spawn_background_fill(
            Arc::clone(&cache),
            move |b_idx| {
                if b_idx >= 1 {
                    return Ok(None);
                }
                let sample = i16::try_from(b_idx + 1).expect("sample");
                Ok(Some(vec![sample; 100].into_boxed_slice()))
            },
            cancel,
            move |filled, total| {
                assert!(filled <= total);
                saw_progress_cb.store(true, Ordering::Relaxed);
            },
        );
        handle.join().expect("join").expect("fill");
        assert!(saw_progress.load(Ordering::Relaxed));
        assert_eq!(cache.total_frames(), 100);
    }

    #[test]
    fn hot_read_protects_block_from_lru_eviction() {
        // Budget = 2 blocks, RAM-only.
        let block_frames = 256usize;
        let block_bytes = block_frames * 2;
        let mut cfg = AudioCacheConfig::new(48_000, 1, (block_frames * 3) as u64, block_bytes * 2);
        cfg.block_frames = block_frames;
        let cache = AudioCache::<i16>::new(cfg).expect("cache");

        cache
            .put_block(0, vec![10; block_frames].into_boxed_slice())
            .expect("b0");
        cache
            .put_block(1, vec![20; block_frames].into_boxed_slice())
            .expect("b1");

        // Hot-read block 0 so it gets a second chance over untouched block 1.
        let mut out = [0i16; 8];
        assert_eq!(cache.read_frames(0, &mut out).expect("read b0"), 8);
        assert_eq!(out, [10; 8]);

        // Inserting block 2 must evict untouched block 1, keeping hot block 0 resident.
        cache
            .put_block(2, vec![30; block_frames].into_boxed_slice())
            .expect("b2");
        assert_eq!(cache.block_state(0).expect("s0"), BlockState::Exact);
        assert_eq!(cache.block_state(1).expect("s1"), BlockState::Empty);
        assert_eq!(cache.block_state(2).expect("s2"), BlockState::Exact);
    }

    #[test]
    fn put_block_rejects_unaligned_channels_and_ignores_empty_slice() {
        let mut cfg = AudioCacheConfig::new(48_000, 2, 256, 65_536);
        cfg.block_frames = 128;
        let cache = AudioCache::<i16>::new(cfg).expect("cache");

        // Unaligned sample count (3 samples for stereo) must fail.
        assert!(matches!(
            cache.put_block(0, vec![1i16; 3].into_boxed_slice()),
            Err(AudioCacheError::InvalidConfig(_))
        ));

        // Empty slice is a no-op and does not advance frontier or mark block present.
        assert!(
            !cache
                .put_block_with_state(0, Vec::new().into_boxed_slice(), BlockState::Exact)
                .expect("empty noop")
        );
        assert_eq!(cache.block_state(0).expect("s0"), BlockState::Empty);
        assert_eq!(cache.sequential_frontier(), 0);
    }

    #[test]
    fn empty_block_read_zero_fills_under_shared_lock_without_write_lock() {
        let mut cfg = AudioCacheConfig::new(48_000, 1, 512, 65_536);
        cfg.block_frames = 256;
        let cache = AudioCache::<i16>::new(cfg).expect("cache");

        // Hold a shared read lock while reading an empty block: must not deadlock (no write lock).
        let _read_guard = cache.inner.read().expect("read guard");
        let mut single = [99i16; 16];
        assert_eq!(cache.read_frames(0, &mut single).expect("single"), 16);
        assert_eq!(single, [0i16; 16]);

        let mut multi = [77i16; 32];
        assert_eq!(cache.read_frames(240, &mut multi).expect("multi"), 32);
        assert_eq!(multi, [0i16; 32]);
    }

    #[test]
    fn reload_slot_errors_on_truncated_spill_file() {
        let dir = tempdir().expect("tmp");
        let block_frames = 128usize;
        let block_bytes = block_frames * 2;
        let mut cfg = AudioCacheConfig::new(48_000, 1, (block_frames * 2) as u64, block_bytes);
        cfg.block_frames = block_frames;
        cfg.spill_dir = Some(dir.path().to_path_buf());
        let cache = AudioCache::<i16>::new(cfg).expect("cache");

        cache
            .put_block(0, vec![42; block_frames].into_boxed_slice())
            .expect("b0");
        cache
            .put_block(1, vec![84; block_frames].into_boxed_slice())
            .expect("b1");
        // Reload block 0 so both block 0 and block 1 are marked `on_disk = true`.
        let mut out = [0i16; 16];
        assert_eq!(cache.read_frames(0, &mut out).expect("reload b0"), 16);
        assert_eq!(out, [42; 16]);

        // Truncate the spill file so block 1's region is missing.
        {
            let spill = cache.spill.lock().expect("lock");
            spill
                .file
                .as_ref()
                .expect("spill")
                .set_len(10)
                .expect("truncate");
        }

        // Reading block 1 evicts block 0 (already on disk, no write) and fails with UnexpectedEof.
        assert!(matches!(
            cache.read_frames(block_frames as u64, &mut out),
            Err(AudioCacheError::Io(ref e)) if e.kind() == std::io::ErrorKind::UnexpectedEof
        ));
    }

    #[test]
    fn lazy_spill_dir_not_created_before_eviction() {
        let dir = tempdir().expect("tmp");
        let spill_root = dir.path().join("lazy-spill-nested");
        let block_frames = 128usize;
        let block_bytes = block_frames * 2;
        let mut cfg = AudioCacheConfig::new(48_000, 1, (block_frames * 2) as u64, block_bytes);
        cfg.block_frames = block_frames;
        cfg.spill_dir = Some(spill_root.clone());
        let cache = AudioCache::<i16>::new(cfg).expect("cache");

        // Opening and filling within the RAM budget must NOT touch the filesystem.
        cache
            .put_block(0, vec![11; block_frames].into_boxed_slice())
            .expect("b0");
        assert!(
            !spill_root.exists(),
            "spill_dir must stay uncreated before eviction"
        );
        assert!(cache.spill.lock().expect("lock").file.is_none());

        // Exceeding max_ram_bytes spills block 0 lazily and creates spill_dir + spill_file.
        cache
            .put_block(1, vec![22; block_frames].into_boxed_slice())
            .expect("b1");
        assert!(
            spill_root.exists(),
            "spill_dir must exist after first eviction"
        );
        assert!(cache.spill.lock().expect("lock").file.is_some());

        let mut out = [0i16; 16];
        assert_eq!(cache.read_frames(0, &mut out).expect("reload b0"), 16);
        assert_eq!(out, [11; 16]);
    }

    #[test]
    fn pcm_sample_f32_spill_roundtrip_and_short_read_zero_fill() {
        let dir = tempdir().expect("tmp");
        let block_frames = 128usize;
        let block_bytes = block_frames * 4;
        let mut cfg = AudioCacheConfig::new(48_000, 1, (block_frames * 2) as u64, block_bytes);
        cfg.block_frames = block_frames;
        cfg.spill_dir = Some(dir.path().to_path_buf());
        let cache = AudioCache::<f32>::new(cfg).expect("cache");

        let src0: Vec<f32> = (0..block_frames)
            .map(|i| (i as f32) * 0.005 - 0.3)
            .collect();
        cache
            .put_block(0, src0.clone().into_boxed_slice())
            .expect("b0");
        cache
            .put_block(1, vec![0.5f32; block_frames].into_boxed_slice())
            .expect("b1");

        let mut out = vec![0.0f32; block_frames];
        assert_eq!(
            cache.read_frames(0, &mut out).expect("reload f32"),
            block_frames
        );
        assert_eq!(out, src0);

        // Short byte slice passed to read_le_bytes zero-fills trailing samples.
        let mut dst = [1.0f32; 4];
        f32::read_le_bytes(&0.25f32.to_le_bytes(), &mut dst);
        assert_eq!(dst, [0.25, 0.0, 0.0, 0.0]);
    }

    #[test]
    fn fast_paths_match_exact_semantics_on_cross_block_partial_revisions_and_recycled_reload() {
        // 1. Two-block fast path with partial block 0, empty block 1, and populated block 2.
        let mut cfg = AudioCacheConfig::new(48_000, 2, 128 * 3, 64 * 1024);
        cfg.block_frames = 128;
        let cache = AudioCache::<i16>::new(cfg).expect("cache");
        // Partial block 0: only 120 stereo frames (last 8 frames must zero-fill).
        cache
            .put_block(0, vec![11i16; 120 * 2].into_boxed_slice())
            .expect("b0");
        cache
            .put_block(2, vec![33i16; 128 * 2].into_boxed_slice())
            .expect("b2");

        // Cross-block read spanning end of partial block 0 (frames 116..128) and empty block 1 (frames 128..132).
        let mut out = vec![99i16; 16 * 2];
        assert_eq!(cache.read_frames(116, &mut out).expect("read 0-1"), 16);
        assert_eq!(&out[..4 * 2], &[11i16; 8]);
        assert_eq!(&out[4 * 2..], &[0i16; 24]);

        // Single-block vs multi-block vs out-of-range range_revision.
        let r0 = cache.range_revision(0, 128).expect("r0");
        let r1 = cache.range_revision(128, 256).expect("r1");
        let r2 = cache.range_revision(256, 384).expect("r2");
        assert!(r0 > 0);
        assert_eq!(r1, 0);
        assert!(r2 > r0);
        assert_eq!(cache.range_revision(0, 384).expect("r02"), r2);
        assert_eq!(cache.range_revision(10_000, 10_100).expect("oor"), 0);

        // 2. Recycled buffer reload across alternating full blocks leaves zero stale samples.
        let dir = tempdir().expect("tmp");
        let bf = 128usize;
        let mut scfg = AudioCacheConfig::new(48_000, 2, (bf * 2) as u64, bf * 2 * 2);
        scfg.block_frames = bf;
        scfg.spill_dir = Some(dir.path().to_path_buf());
        let spill = AudioCache::<i16>::new(scfg).expect("spill");
        let b0: Vec<i16> = (0..bf * 2)
            .map(|i| i16::try_from(i % 1000).expect("v"))
            .collect();
        let b1: Vec<i16> = (0..bf * 2)
            .map(|i| -i16::try_from((i + 7) % 1000).expect("v"))
            .collect();
        spill
            .put_block(0, b0.clone().into_boxed_slice())
            .expect("sb0");
        spill
            .put_block(1, b1.clone().into_boxed_slice())
            .expect("sb1");

        let mut check = vec![0i16; bf * 2];
        for round in 0..4 {
            let (start, expected) = if round % 2 == 0 {
                (0u64, &b0)
            } else {
                (bf as u64, &b1)
            };
            assert_eq!(spill.read_frames(start, &mut check).expect("reload"), bf);
            assert_eq!(&check, expected);
        }
    }

    #[test]
    fn sequential_frontier_short_block_does_not_false_positive_uncached_tail() {
        let cfg = AudioCacheConfig::new(48_000, 1, 131_072, 16 * 1024 * 1024);
        let cache = AudioCache::<i16>::new(cfg).expect("cache");

        // Block 0 only holds 10_000 of 65_536 frames: [0..10_000) is cached, [10_000..11_024) is NOT.
        cache
            .put_block(0, vec![7i16; 10_000].into_boxed_slice())
            .expect("put short block 0");
        assert_eq!(cache.sequential_frontier(), 10_000);
        assert!(cache.has_range(0, 10_000).expect("cached prefix"));
        assert!(
            !cache
                .has_range(10_000, 1_024)
                .expect("uncached tail of block 0")
        );
        assert!(!cache.try_has_range(10_000, 1_024));

        // Filling block 1 does not advance frontier across the uncached gap in block 0.
        cache
            .put_block(1, vec![9i16; 65_536].into_boxed_slice())
            .expect("put block 1");
        assert_eq!(cache.sequential_frontier(), 10_000);
        assert!(!cache.has_range(10_000, 1_024).expect("still uncached"));
        assert!(cache.has_range(65_536, 1_024).expect("block 1 cached"));

        // Overwriting block 0 with full 65_536 Exact advances frontier across both blocks.
        cache
            .put_block(0, vec![8i16; 65_536].into_boxed_slice())
            .expect("put full block 0");
        assert_eq!(cache.sequential_frontier(), 131_072);
        assert!(cache.has_range(10_000, 1_024).expect("now cached"));
    }

    #[test]
    fn spawn_background_fill_probes_all_blocks_when_initial_total_frames_is_zero() {
        let mut cfg = AudioCacheConfig::new(48_000, 1, 0, 1024 * 1024);
        cfg.block_frames = 1_024;
        let cache = Arc::new(AudioCache::<i16>::new(cfg).expect("cache"));
        let cancel = Arc::new(AtomicBool::new(false));
        let handle = spawn_background_fill(
            Arc::clone(&cache),
            move |b_idx| {
                if b_idx < 4 {
                    let s = i16::try_from(b_idx + 1).expect("sample");
                    Ok(Some(vec![s; 1_024].into_boxed_slice()))
                } else {
                    Ok(None)
                }
            },
            cancel,
            |_, _| {},
        );
        handle.join().expect("join").expect("fill");
        assert_eq!(cache.filled_frames(), 4_096);
        assert_eq!(cache.total_frames(), 4_096);
        assert!(cache.has_range(0, 4_096).expect("all 4 blocks cached"));
    }

    #[test]
    fn spawn_background_fill_decodes_past_underestimated_total_frames() {
        let mut cfg = AudioCacheConfig::new(48_000, 1, 100, 1024 * 1024);
        cfg.block_frames = 256;
        let cache = Arc::new(AudioCache::<i16>::new(cfg).expect("cache"));
        let cancel = Arc::new(AtomicBool::new(false));
        let handle = spawn_background_fill(
            Arc::clone(&cache),
            move |b_idx| {
                if b_idx < 3 {
                    let s = i16::try_from((b_idx + 1) * 11).expect("sample");
                    Ok(Some(vec![s; 256].into_boxed_slice()))
                } else {
                    Ok(None)
                }
            },
            cancel,
            |_, _| {},
        );
        handle.join().expect("join").expect("fill");
        assert_eq!(cache.filled_frames(), 3 * 256);
        assert_eq!(cache.total_frames(), 3 * 256);
        let mut out = [0i16; 16];
        assert_eq!(cache.read_frames(2 * 256, &mut out).expect("read b2"), 16);
        assert_eq!(out, [33; 16]);
    }

    #[test]
    fn disk_spill_and_reload_do_not_hold_cache_lock_across_io() {
        let dir = tempdir().expect("tmp");
        let bf = 64usize;
        let mut cfg = AudioCacheConfig::new(48_000, 1, (bf * 4) as u64, bf * 2 * 2);
        cfg.block_frames = bf;
        cfg.spill_dir = Some(dir.path().to_path_buf());
        let cache = Arc::new(AudioCache::<i16>::new(cfg).expect("cache"));

        cache
            .put_block(0, vec![10i16; bf].into_boxed_slice())
            .expect("b0");
        cache
            .put_block(1, vec![20i16; bf].into_boxed_slice())
            .expect("b1");

        let io_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let io_calls_hook = Arc::clone(&io_calls);
        let cache_hook = Arc::clone(&cache);
        {
            let mut spill = cache.spill.lock().expect("spill lock");
            spill.on_io = Some(Arc::new(move || {
                io_calls_hook.fetch_add(1, Ordering::AcqRel);
                // Must acquire shared read lock immediately while spill/reload I/O runs.
                assert!(
                    cache_hook.try_has_range(bf as u64, 8),
                    "cache read lock was held across disk I/O"
                );
                let mut tmp = [0i16; 8];
                assert_eq!(
                    cache_hook
                        .read_frames(bf as u64, &mut tmp)
                        .expect("concurrent RAM read during I/O"),
                    8
                );
                assert_eq!(tmp, [20i16; 8]);
            }));
        }

        // Evicts and spills block 0 to disk while block 1 remains readable in RAM.
        cache
            .put_block(2, vec![30i16; bf].into_boxed_slice())
            .expect("b2 spill b0");
        // Reloads block 0 from disk (spilling block 1 first), verifying RAM reads never stall.
        let mut out = [0i16; 8];
        assert_eq!(cache.read_frames(0, &mut out).expect("reload b0"), 8);
        assert_eq!(out, [10i16; 8]);
        assert!(io_calls.load(Ordering::Acquire) >= 2);
    }

    #[test]
    fn spill_disk_full_and_cap_degrade_gracefully_without_aborting_decode() {
        let dir = tempdir().expect("tmp");
        let bf = 64usize;
        let mut cfg = AudioCacheConfig::new(48_000, 1, (bf * 8) as u64, bf * 2 * 2);
        cfg.block_frames = bf;
        cfg.spill_dir = Some(dir.path().to_path_buf());
        let cache = Arc::new(AudioCache::<i16>::new(cfg).expect("cache"));

        // 1. Spill cap: allow at most 1 block (128 bytes) on disk.
        cache.set_max_spill_bytes((bf * 2) as u64);
        cache
            .put_block(0, vec![10i16; bf].into_boxed_slice())
            .expect("b0");
        cache
            .put_block(1, vec![20i16; bf].into_boxed_slice())
            .expect("b1");
        cache
            .put_block(2, vec![30i16; bf].into_boxed_slice())
            .expect("b2");
        assert!(cache.spilled_bytes() <= (bf * 2) as u64);
        assert!(cache.ram_bytes().expect("ram") <= bf * 2 * 2);

        // 2. Simulate disk full when inserting blocks 3..6 via background fill:
        //    must NEVER return Err or abort decoding; remaining blocks decode and read back cleanly.
        cache.set_fail_spill_write_for_test(true);
        cache.set_max_spill_bytes(u64::MAX);
        let cancel = Arc::new(AtomicBool::new(false));
        let handle = spawn_background_fill(
            Arc::clone(&cache),
            move |b_idx| {
                if b_idx < 6 {
                    Ok(Some(
                        vec![i16::try_from((b_idx + 1) * 10).unwrap(); bf].into_boxed_slice(),
                    ))
                } else {
                    Ok(None)
                }
            },
            cancel,
            |_, _| {},
        );
        handle
            .join()
            .expect("join")
            .expect("decode must not abort on disk full");
        assert!(cache.spill_disabled());
        assert!(cache.ram_bytes().expect("ram") <= bf * 2 * 2);

        // Most recently decoded tail blocks remain readable in RAM while evicted unspilled blocks
        // were cleanly downgraded to BlockState::Empty (re-decodable on demand).
        let mut out = [0i16; 8];
        assert_eq!(
            cache
                .read_frames((bf * 5) as u64, &mut out)
                .expect("read tail"),
            8
        );
        assert_eq!(out, [60i16; 8]);
        assert!(!cache.has_range(bf as u64, bf).expect("has_range"));
    }

    #[cfg(windows)]
    #[test]
    fn windows_spill_file_marks_sparse_attribute_on_ntfs() {
        let dir = tempdir().expect("tmp");
        let bf = 64usize;
        // Simulate sparse seek/evict far at block 10,000 (without creating giant physical allocation).
        let mut cfg = AudioCacheConfig::new(48_000, 1, (bf * 10_002) as u64, bf * 2);
        cfg.block_frames = bf;
        cfg.spill_dir = Some(dir.path().to_path_buf());
        let cache = AudioCache::<i16>::new(cfg).expect("cache");

        cache
            .put_block(10_000, vec![77i16; bf].into_boxed_slice())
            .expect("sparse eof block");
        cache
            .put_block(10_001, vec![88i16; bf].into_boxed_slice())
            .expect("trigger spill of block 10_000");

        let spill = cache.spill.lock().expect("spill");
        let file = spill.file.as_ref().expect("spill file created");
        if let Some(is_sparse) = crate::ffi::is_sparse(file) {
            assert!(
                is_sparse,
                "spill file should have FILE_ATTRIBUTE_SPARSE_FILE"
            );
        }
    }

    #[test]
    fn w19_t21_set_exact_total_frames_shrinks_overestimated_vbr_and_stops_zero_padding() {
        let bf = 256usize;
        // Simulate a VBR container whose header overestimated 4 full blocks (1024 frames)
        // when the actual decoded stream ended after 1 full block + 60 frames (316 frames).
        let mut cfg = AudioCacheConfig::new(48_000, 2, (bf * 4) as u64, 1 << 20);
        cfg.block_frames = bf;
        let cache = AudioCache::<i16>::new(cfg).expect("cache");

        cache
            .put_block(0, vec![111i16; bf * 2].into_boxed_slice())
            .expect("block 0");
        cache
            .put_block(1, vec![222i16; 60 * 2].into_boxed_slice())
            .expect("partial block 1");
        // Also populate a stale provisional block beyond EOF to verify RAM + slot cleanup.
        cache
            .put_block_with_state(
                3,
                vec![333i16; bf * 2].into_boxed_slice(),
                BlockState::Provisional,
            )
            .expect("provisional past eof");

        let exact = (bf + 60) as u64;
        assert_eq!(cache.total_frames(), (bf * 4) as u64);

        cache
            .set_exact_total_frames(exact)
            .expect("shrink to exact EOF");

        assert_eq!(cache.total_frames(), exact);
        assert_eq!(cache.sequential_frontier(), exact);
        assert_eq!(cache.block_state(3).expect("state 3"), BlockState::Empty);
        assert_eq!(
            cache.ram_bytes().expect("ram"),
            (bf + 60) * 2 * std::mem::size_of::<i16>()
        );

        // Reading straddling EOF returns ONLY the real remaining frames (no trailing zeros).
        let mut tail = [999i16; 20 * 2];
        let got = cache.read_frames(exact - 5, &mut tail).expect("read tail");
        assert_eq!(got, 5);
        assert!(tail[..10].iter().all(|&s| s == 222));

        // Reading at or past exact EOF returns 0 frames.
        let mut past = [999i16; 8 * 2];
        assert_eq!(cache.read_frames(exact, &mut past).expect("read eof"), 0);
        assert!(!cache.has_range(exact, 1).expect("has_range eof"));
        assert!(
            cache
                .has_range(0, usize::try_from(exact).expect("exact"))
                .expect("has_range valid")
        );

        // Shrinking to 0 clears all cached blocks and reports 0 frames.
        cache.set_exact_total_frames(0).expect("shrink to 0");
        assert_eq!(cache.total_frames(), 0);
        assert_eq!(cache.sequential_frontier(), 0);
        assert_eq!(cache.ram_bytes().expect("ram 0"), 0);
        assert_eq!(cache.read_frames(0, &mut past).expect("read 0"), 0);
    }

    #[test]
    fn media_08_read_cached_frames_stops_at_empty_blocks_and_keeps_genuine_silence() {
        let dir = tempdir().expect("spill dir");
        let bf = 64usize;
        let mut cfg = AudioCacheConfig::new(48_000, 1, (bf * 4) as u64, bf * 2 * 2);
        cfg.block_frames = bf;
        cfg.spill_dir = Some(dir.path().to_path_buf());
        let cache = AudioCache::<i16>::new(cfg).expect("cache");

        // Block 0: non-zero PCM (spills when block 3 enters); Block 1: genuine silence;
        // Block 2: Empty; Block 3: PCM.
        cache
            .put_block(0, vec![1_000i16; bf].into_boxed_slice())
            .expect("put b0");
        cache
            .put_block(1, vec![0i16; bf].into_boxed_slice())
            .expect("put b1 silence");
        cache
            .put_block(3, vec![2_000i16; bf].into_boxed_slice())
            .expect("put b3");

        let mut out = vec![99i16; bf * 3];
        // Reloads spilled b0, reads genuine silence b1, and stops BEFORE Empty block 2.
        assert_eq!(
            cache.read_cached_frames(0, &mut out).expect("read 0.."),
            bf * 2
        );
        assert!(out[..bf].iter().all(|&s| s == 1_000));
        assert!(out[bf..bf * 2].iter().all(|&s| s == 0));

        // Reading directly at Empty block 2 returns 0 frames without zero-filling.
        out.fill(99);
        assert_eq!(
            cache
                .read_cached_frames((bf * 2) as u64, &mut out)
                .expect("read empty b2"),
            0
        );
        assert!(out.iter().all(|&s| s == 99));

        // Direct read on genuine silence block 1 succeeds with `bf` zero frames.
        assert_eq!(
            cache
                .read_cached_frames(bf as u64, &mut out[..bf])
                .expect("read silence b1"),
            bf
        );
        assert!(out[..bf].iter().all(|&s| s == 0));
    }
}
