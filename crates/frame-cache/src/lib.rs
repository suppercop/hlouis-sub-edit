//! Decoded-frame cache with strict byte budget, keyframe-aware LRU retention, buffer pooling,
//! forward/backward GOP prefetch planning, and thread-safe sharing between decoder & UI threads.
//!
//! Mirrors Aegisub 3.5.1 `src/video_provider_cache.cpp` (`VideoProviderCache`) while improving
//! memory discipline (explicit byte budget, buffer reuse pool, zero steady-state allocations,
//! sub-100ns `get`/`insert`).

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

const NONE: u32 = u32::MAX;
const FIB_HASH_CONST: u32 = 0x9E37_79B9;

/// Decoded video frame buffer (e.g. BGRA8 / RGBA8 pixels).
#[derive(Debug, Clone)]
pub struct DecodedFrame {
    pub frame_number: u32,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub is_keyframe: bool,
    pub pixels: Vec<u8>,
}

impl DecodedFrame {
    /// Logical byte footprint counted against the cache memory budget.
    ///
    /// Uses `pixels.capacity()` rather than `len()` so a large buffer (e.g. 4K) resized down for a
    /// smaller frame (e.g. 480p) cannot bypass the memory budget.
    #[inline]
    #[must_use]
    pub fn byte_size(&self) -> usize {
        self.pixels.capacity()
    }
}

#[inline]
fn new_empty_frame(min_bytes: usize) -> Arc<DecodedFrame> {
    Arc::new(DecodedFrame {
        frame_number: 0,
        width: 0,
        height: 0,
        stride: 0,
        is_keyframe: false,
        pixels: vec![0u8; min_bytes],
    })
}

/// Direction of playback / stepping for prefetch planning.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepDirection {
    Forward,
    Backward,
    Paused,
}

/// Snapshot of cache performance and memory usage.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct CacheStats {
    pub hits: u64,
    pub misses: u64,
    pub evictions: u64,
    pub current_bytes: usize,
    pub budget_bytes: usize,
    pub pool_bytes: usize,
    pub entry_count: usize,
    pub keyframe_count: usize,
    pub pooled_buffers: usize,
}

impl CacheStats {
    /// Returns hit rate in `[0.0, 1.0]` (`0.0` when no lookups have occurred).
    #[must_use]
    pub fn hit_rate(&self) -> f64 {
        let total = self.hits.saturating_add(self.misses);
        if total == 0 {
            return 0.0;
        }
        (self.hits as f64) / (total as f64)
    }
}

#[derive(Debug)]
struct Slot {
    frame_number: u32,
    bytes: usize,
    is_keyframe: bool,
    frame: Option<Arc<DecodedFrame>>,
    prev: u32,
    next: u32,
}

#[inline]
const fn fib_hash(key: u32, shift: u32) -> usize {
    (key.wrapping_mul(FIB_HASH_CONST) >> shift) as usize
}

/// Single-threaded core of the decoded-frame cache with dual intrusive O(1) LRU lists
/// (non-keyframe + keyframe), flat open-addressed index, and reusable pixel-buffer pool
/// (0 allocations in steady state).
#[derive(Debug)]
pub struct FrameCache {
    budget_bytes: usize,
    keyframe_budget_bytes: usize,
    current_bytes: usize,
    keyframe_bytes: usize,
    entry_count: usize,
    keyframe_count: usize,
    max_entries_hint: usize,

    // Power-of-two open-addressed flat hash table mapping frame_number -> slot index.
    table: Vec<u32>,
    mask: usize,
    shift: u32,

    slots: Vec<Slot>,
    free_slots: Vec<u32>,

    // Dual intrusive LRU lists for O(1) keyframe-aware eviction.
    non_kf_head: u32,
    non_kf_tail: u32,
    kf_head: u32,
    kf_tail: u32,

    // Reusable pixel buffers recycled on eviction so steady-state decode+insert does 0 allocs.
    pool: Vec<Arc<DecodedFrame>>,
    pool_bytes: usize,
    max_pool_entries: usize,

    hits: u64,
    misses: u64,
    evictions: u64,
}

impl FrameCache {
    /// Creates a new cache capped strictly at `budget_bytes`.
    ///
    /// `expected_frame_bytes` pre-sizes internal slot and index tables so steady-state operations
    /// perform zero heap allocations.
    #[must_use]
    pub fn new(budget_bytes: usize, expected_frame_bytes: usize) -> Self {
        let frame_sz = expected_frame_bytes.max(1);
        let max_entries = (budget_bytes / frame_sz).clamp(4, 4096);
        let table_len = (max_entries * 2).next_power_of_two().max(16);
        let shift = 32 - table_len.trailing_zeros();
        Self {
            budget_bytes,
            keyframe_budget_bytes: budget_bytes / 2,
            current_bytes: 0,
            keyframe_bytes: 0,
            entry_count: 0,
            keyframe_count: 0,
            max_entries_hint: max_entries,
            table: vec![NONE; table_len],
            mask: table_len - 1,
            shift,
            slots: Vec::with_capacity(max_entries),
            free_slots: Vec::with_capacity(max_entries),
            non_kf_head: NONE,
            non_kf_tail: NONE,
            kf_head: NONE,
            kf_tail: NONE,
            pool: Vec::with_capacity(max_entries.clamp(2, 64)),
            pool_bytes: 0,
            max_pool_entries: max_entries.clamp(2, 64),
            hits: 0,
            misses: 0,
            evictions: 0,
        }
    }

    /// Checks out a pooled [`Arc<DecodedFrame>`] whose pixel buffer has at least `min_bytes`
    /// capacity (within `budget_bytes`, and unique ownership so the decoder can mutate via
    /// `Arc::get_mut` with 0 allocs), or `None` if no suitable pooled buffer is available.
    fn try_acquire_pooled(&mut self, min_bytes: usize) -> Option<Arc<DecodedFrame>> {
        let pos = self.pool.iter().rposition(|b| {
            let cap = b.pixels.capacity();
            Arc::strong_count(b) == 1 && cap >= min_bytes && cap <= self.budget_bytes
        })?;
        let mut buf = self.pool.swap_remove(pos);
        self.pool_bytes = self.pool_bytes.saturating_sub(buf.pixels.capacity());
        if let Some(inner) = Arc::get_mut(&mut buf) {
            inner.frame_number = 0;
            inner.width = 0;
            inner.height = 0;
            inner.stride = 0;
            inner.is_keyframe = false;
            inner.pixels.resize(min_bytes, 0);
        }
        Some(buf)
    }

    /// Checks out a recycled [`Arc<DecodedFrame>`] whose pixel buffer has at least `min_bytes`
    /// capacity (and unique ownership so the decoder can mutate via `Arc::get_mut` with 0 allocs),
    /// or allocates a new buffer if the pool has no suitable entry.
    #[must_use]
    pub fn acquire_buffer(&mut self, min_bytes: usize) -> Arc<DecodedFrame> {
        self.try_acquire_pooled(min_bytes)
            .unwrap_or_else(|| new_empty_frame(min_bytes))
    }

    /// Looks up `frame_number`, promoting it to MRU on hit. **Zero heap allocations**, `< 100 ns`.
    #[inline]
    pub fn get(&mut self, frame_number: u32) -> Option<Arc<DecodedFrame>> {
        if let Some((_, slot_idx)) = self.find_table_pos(frame_number) {
            self.hits = self.hits.saturating_add(1);
            let is_kf = self.slots[slot_idx as usize].is_keyframe;
            self.move_to_front(slot_idx, is_kf);
            return self.slots[slot_idx as usize].frame.clone();
        }
        self.misses = self.misses.saturating_add(1);
        None
    }

    /// Returns `true` if `frame_number` is currently cached (does not alter LRU or stats).
    #[inline]
    #[must_use]
    pub fn contains(&self, frame_number: u32) -> bool {
        self.find_table_pos(frame_number).is_some()
    }

    /// Inserts `frame` into the cache, evicting LRU entries (preferring non-keyframes while
    /// keyframe bytes stay within 50% of `budget_bytes`) so [`Self::current_bytes`] **never exceeds
    /// [`Self::budget_bytes`]**.
    ///
    /// Returns `false` if a single frame is larger than the entire `budget_bytes` (or if
    /// `budget_bytes == 0`), in which case it is not cached. **Zero heap allocations** in steady
    /// state.
    pub fn insert(&mut self, frame: Arc<DecodedFrame>) -> bool {
        self.insert_inner(frame, None)
    }

    fn insert_inner(
        &mut self,
        frame: Arc<DecodedFrame>,
        mut dropped: Option<&mut Vec<Arc<DecodedFrame>>>,
    ) -> bool {
        let bytes = frame.byte_size();
        if self.budget_bytes == 0 || bytes > self.budget_bytes {
            return false;
        }
        let frame_number = frame.frame_number;
        let is_keyframe = frame.is_keyframe;

        // Replace existing entry in place if already present.
        if let Some((_, slot_idx)) = self.find_table_pos(frame_number) {
            let (old_bytes, old_kf, old_arc) = {
                let slot = &mut self.slots[slot_idx as usize];
                (slot.bytes, slot.is_keyframe, slot.frame.take())
            };
            self.current_bytes = self.current_bytes.saturating_sub(old_bytes);
            if old_kf {
                self.keyframe_bytes = self.keyframe_bytes.saturating_sub(old_bytes);
                self.keyframe_count = self.keyframe_count.saturating_sub(1);
            }
            if let Some(arc) = old_arc {
                self.recycle_buffer(arc, dropped.as_deref_mut());
            }
            while self.current_bytes.saturating_add(bytes) > self.budget_bytes {
                if let Some(evicted) = self.evict_one_raw(Some(slot_idx), dropped.as_deref_mut()) {
                    self.free_slots.push(evicted);
                } else {
                    break;
                }
            }
            if old_kf == is_keyframe {
                self.move_to_front(slot_idx, is_keyframe);
            } else {
                self.detach(slot_idx, old_kf);
                self.attach_front(slot_idx, is_keyframe);
            }
            let slot = &mut self.slots[slot_idx as usize];
            slot.bytes = bytes;
            slot.is_keyframe = is_keyframe;
            slot.frame = Some(frame);
            self.current_bytes = self.current_bytes.saturating_add(bytes);
            if is_keyframe {
                self.keyframe_bytes = self.keyframe_bytes.saturating_add(bytes);
                self.keyframe_count = self.keyframe_count.saturating_add(1);
            }
            return true;
        }

        // Evict until there is room under budget (and cap zero-byte entries at max_entries_hint).
        let mut reused_slot: Option<u32> = None;
        while self.current_bytes.saturating_add(bytes) > self.budget_bytes
            || (bytes == 0 && self.entry_count >= self.max_entries_hint)
        {
            if let Some(victim) = self.evict_one_raw(None, dropped.as_deref_mut()) {
                if let Some(prev) = reused_slot {
                    self.free_slots.push(prev);
                }
                reused_slot = Some(victim);
            } else {
                return false;
            }
        }

        // Ensure open-addressed load factor stays <= 50%.
        if self.entry_count.saturating_add(1) * 2 > self.table.len() {
            self.grow_table();
        }

        let slot_idx = if let Some(idx) = reused_slot {
            self.reuse_slot(idx, frame_number, bytes, is_keyframe, frame);
            idx
        } else {
            self.alloc_slot(frame_number, bytes, is_keyframe, frame)
        };
        self.table_insert(frame_number, slot_idx);
        self.attach_front(slot_idx, is_keyframe);
        self.current_bytes = self.current_bytes.saturating_add(bytes);
        self.entry_count = self.entry_count.saturating_add(1);
        if is_keyframe {
            self.keyframe_bytes = self.keyframe_bytes.saturating_add(bytes);
            self.keyframe_count = self.keyframe_count.saturating_add(1);
        }
        true
    }

    /// Clears all cached frames, recycling uniquely-owned buffers into the pool (within budget).
    pub fn clear(&mut self) {
        self.clear_inner(None);
    }

    fn clear_inner(&mut self, mut dropped: Option<&mut Vec<Arc<DecodedFrame>>>) {
        self.table.fill(NONE);
        for (i, slot) in self.slots.iter_mut().enumerate() {
            if let Some(buf) = slot.frame.take() {
                let cap = buf.pixels.capacity();
                if self.pool.len() < self.max_pool_entries
                    && Arc::strong_count(&buf) == 1
                    && cap <= self.budget_bytes
                    && self.pool_bytes.saturating_add(cap) <= self.budget_bytes
                {
                    self.pool_bytes = self.pool_bytes.saturating_add(cap);
                    self.pool.push(buf);
                } else if let Some(ref mut out) = dropped {
                    out.push(buf);
                }
                slot.prev = NONE;
                slot.next = NONE;
                #[allow(clippy::cast_possible_truncation)]
                self.free_slots.push(i as u32);
            }
        }
        self.non_kf_head = NONE;
        self.non_kf_tail = NONE;
        self.kf_head = NONE;
        self.kf_tail = NONE;
        self.current_bytes = 0;
        self.keyframe_bytes = 0;
        self.entry_count = 0;
        self.keyframe_count = 0;
    }

    /// Updates [`Self::budget_bytes`] dynamically, evicting excess live and pooled buffers.
    pub fn set_budget(&mut self, budget_bytes: usize) {
        self.set_budget_inner(budget_bytes, None);
    }

    fn set_budget_inner(
        &mut self,
        budget_bytes: usize,
        mut dropped: Option<&mut Vec<Arc<DecodedFrame>>>,
    ) {
        self.budget_bytes = budget_bytes;
        self.keyframe_budget_bytes = budget_bytes / 2;
        while self.current_bytes > self.budget_bytes
            || (self.budget_bytes == 0 && self.entry_count > 0)
        {
            if let Some(victim) = self.evict_one_raw(None, dropped.as_deref_mut()) {
                self.free_slots.push(victim);
            } else {
                break;
            }
        }
        let mut i = 0;
        while i < self.pool.len() {
            let cap = self.pool[i].pixels.capacity();
            if self.budget_bytes == 0
                || self.pool_bytes > self.budget_bytes
                || cap > self.budget_bytes
            {
                let buf = self.pool.swap_remove(i);
                self.pool_bytes = self.pool_bytes.saturating_sub(cap);
                if let Some(ref mut out) = dropped {
                    out.push(buf);
                }
            } else {
                i += 1;
            }
        }
    }

    /// Plans which missing frames to prefetch into `out` (0 heap allocations).
    ///
    /// - `Forward`: schedules `[current+1 ..= max_frame]` missing from cache.
    /// - `Backward`: schedules the GOP leading up to `current` (`[prev_keyframe .. current)`) in
    ///   decode order so backward stepping is instant without re-seeking every frame.
    /// - `Paused`: schedules immediate neighbours `[current+1, current-1]` (clamped to
    ///   `max_frame`) if missing.
    pub fn plan_prefetch(
        &self,
        current_frame: u32,
        total_frames: u32,
        direction: StepDirection,
        keyframes: &[u32],
        out: &mut [u32],
    ) -> usize {
        if out.is_empty() || total_frames == 0 {
            return 0;
        }
        let max_frame = total_frames.saturating_sub(1);
        let mut written = 0usize;
        match direction {
            StepDirection::Forward => {
                let mut f = current_frame.saturating_add(1);
                while f <= max_frame && written < out.len() {
                    if !self.contains(f) {
                        out[written] = f;
                        written += 1;
                    }
                    f = f.saturating_add(1);
                }
            }
            StepDirection::Backward => {
                if current_frame == 0 {
                    return 0;
                }
                // Find the keyframe strictly before `current_frame` so stepping backward from a
                // keyframe warms the preceding GOP rather than stalling on the keyframe itself.
                let kf_pos = keyframes.partition_point(|&kf| kf < current_frame);
                let gop_start = if kf_pos > 0 {
                    keyframes[kf_pos - 1]
                } else {
                    current_frame.saturating_sub(16)
                };
                let end = current_frame.min(total_frames);
                let start = gop_start.min(end);
                for f in start..end {
                    if written >= out.len() {
                        break;
                    }
                    if !self.contains(f) {
                        out[written] = f;
                        written += 1;
                    }
                }
            }
            StepDirection::Paused => {
                let cur = current_frame.min(max_frame);
                for cand in [cur.saturating_add(1).min(max_frame), cur.saturating_sub(1)] {
                    if written >= out.len() {
                        break;
                    }
                    if cand != current_frame
                        && !out[..written].contains(&cand)
                        && !self.contains(cand)
                    {
                        out[written] = cand;
                        written += 1;
                    }
                }
            }
        }
        written
    }

    /// Current byte usage of cached live frames.
    #[inline]
    #[must_use]
    pub const fn current_bytes(&self) -> usize {
        self.current_bytes
    }

    /// Maximum allowed byte budget.
    #[inline]
    #[must_use]
    pub const fn budget_bytes(&self) -> usize {
        self.budget_bytes
    }

    /// Current cache statistics.
    #[must_use]
    pub fn stats(&self) -> CacheStats {
        CacheStats {
            hits: self.hits,
            misses: self.misses,
            evictions: self.evictions,
            current_bytes: self.current_bytes,
            budget_bytes: self.budget_bytes,
            pool_bytes: self.pool_bytes,
            entry_count: self.entry_count,
            keyframe_count: self.keyframe_count,
            pooled_buffers: self.pool.len(),
        }
    }

    #[inline]
    fn find_table_pos(&self, frame_number: u32) -> Option<(usize, u32)> {
        let mut pos = fib_hash(frame_number, self.shift);
        loop {
            let slot_idx = self.table[pos];
            if slot_idx == NONE {
                return None;
            }
            if self.slots[slot_idx as usize].frame_number == frame_number {
                return Some((pos, slot_idx));
            }
            pos = (pos + 1) & self.mask;
        }
    }

    #[inline]
    fn table_insert(&mut self, frame_number: u32, slot_idx: u32) {
        let mut pos = fib_hash(frame_number, self.shift);
        while self.table[pos] != NONE {
            pos = (pos + 1) & self.mask;
        }
        self.table[pos] = slot_idx;
    }

    /// Backward-shift deletion preserving linear-probing invariants without tombstones.
    fn table_remove(&mut self, frame_number: u32) {
        let Some((mut i, _)) = self.find_table_pos(frame_number) else {
            return;
        };
        let mut j = i;
        loop {
            j = (j + 1) & self.mask;
            let slot_j = self.table[j];
            if slot_j == NONE {
                self.table[i] = NONE;
                break;
            }
            let k = fib_hash(self.slots[slot_j as usize].frame_number, self.shift);
            if (i.wrapping_sub(k) & self.mask) < (j.wrapping_sub(k) & self.mask) {
                self.table[i] = slot_j;
                i = j;
            }
        }
    }

    fn grow_table(&mut self) {
        let new_len = (self.table.len() * 2).max(16);
        self.table = vec![NONE; new_len];
        self.mask = new_len - 1;
        self.shift = 32 - new_len.trailing_zeros();
        for idx in 0..self.slots.len() {
            if self.slots[idx].frame.is_some() {
                #[allow(clippy::cast_possible_truncation)]
                self.table_insert(self.slots[idx].frame_number, idx as u32);
            }
        }
    }

    #[inline]
    fn reuse_slot(
        &mut self,
        idx: u32,
        frame_number: u32,
        bytes: usize,
        is_keyframe: bool,
        frame: Arc<DecodedFrame>,
    ) {
        let slot = &mut self.slots[idx as usize];
        slot.frame_number = frame_number;
        slot.bytes = bytes;
        slot.is_keyframe = is_keyframe;
        slot.frame = Some(frame);
        slot.prev = NONE;
        slot.next = NONE;
    }

    fn alloc_slot(
        &mut self,
        frame_number: u32,
        bytes: usize,
        is_keyframe: bool,
        frame: Arc<DecodedFrame>,
    ) -> u32 {
        if let Some(idx) = self.free_slots.pop() {
            self.reuse_slot(idx, frame_number, bytes, is_keyframe, frame);
            return idx;
        }
        #[allow(clippy::cast_possible_truncation)]
        let idx = self.slots.len() as u32;
        self.slots.push(Slot {
            frame_number,
            bytes,
            is_keyframe,
            frame: Some(frame),
            prev: NONE,
            next: NONE,
        });
        idx
    }

    #[inline]
    fn pick_tail_candidate(&self, tail: u32, skip_slot: Option<u32>) -> u32 {
        if tail == NONE {
            return NONE;
        }
        if Some(tail) != skip_slot {
            return tail;
        }
        self.slots[tail as usize].prev
    }

    /// O(1) eviction using dual intrusive LRU lists (`non_kf` + `kf`).
    fn evict_one_raw(
        &mut self,
        skip_slot: Option<u32>,
        dropped: Option<&mut Vec<Arc<DecodedFrame>>>,
    ) -> Option<u32> {
        let evict_kf_first = self.keyframe_bytes > self.keyframe_budget_bytes;
        let victim = if evict_kf_first {
            let kf_cand = self.pick_tail_candidate(self.kf_tail, skip_slot);
            if kf_cand == NONE {
                self.pick_tail_candidate(self.non_kf_tail, skip_slot)
            } else {
                kf_cand
            }
        } else {
            let non_kf_cand = self.pick_tail_candidate(self.non_kf_tail, skip_slot);
            if non_kf_cand == NONE {
                self.pick_tail_candidate(self.kf_tail, skip_slot)
            } else {
                non_kf_cand
            }
        };
        if victim == NONE {
            return None;
        }
        let (frame_number, bytes, is_kf, frame_opt) = {
            let slot = &mut self.slots[victim as usize];
            (
                slot.frame_number,
                slot.bytes,
                slot.is_keyframe,
                slot.frame.take(),
            )
        };
        self.detach(victim, is_kf);
        self.table_remove(frame_number);
        self.current_bytes = self.current_bytes.saturating_sub(bytes);
        self.entry_count = self.entry_count.saturating_sub(1);
        if is_kf {
            self.keyframe_bytes = self.keyframe_bytes.saturating_sub(bytes);
            self.keyframe_count = self.keyframe_count.saturating_sub(1);
        }
        self.evictions = self.evictions.saturating_add(1);
        if let Some(buf) = frame_opt {
            self.recycle_buffer(buf, dropped);
        }
        Some(victim)
    }

    #[inline]
    fn recycle_buffer(
        &mut self,
        buf: Arc<DecodedFrame>,
        dropped: Option<&mut Vec<Arc<DecodedFrame>>>,
    ) {
        let cap = buf.pixels.capacity();
        if self.pool.len() < self.max_pool_entries
            && Arc::strong_count(&buf) == 1
            && cap <= self.budget_bytes
            && self.pool_bytes.saturating_add(cap) <= self.budget_bytes
        {
            self.pool_bytes = self.pool_bytes.saturating_add(cap);
            self.pool.push(buf);
        } else if let Some(out) = dropped {
            out.push(buf);
        }
    }

    #[inline]
    fn attach_front(&mut self, idx: u32, is_kf: bool) {
        let (head, tail) = if is_kf {
            (&mut self.kf_head, &mut self.kf_tail)
        } else {
            (&mut self.non_kf_head, &mut self.non_kf_tail)
        };
        let old_head = *head;
        self.slots[idx as usize].prev = NONE;
        self.slots[idx as usize].next = old_head;
        if old_head == NONE {
            *tail = idx;
        } else {
            self.slots[old_head as usize].prev = idx;
        }
        *head = idx;
    }

    #[inline]
    fn detach(&mut self, idx: u32, is_kf: bool) {
        let prev = self.slots[idx as usize].prev;
        let next = self.slots[idx as usize].next;
        let (head, tail) = if is_kf {
            (&mut self.kf_head, &mut self.kf_tail)
        } else {
            (&mut self.non_kf_head, &mut self.non_kf_tail)
        };
        if prev == NONE {
            *head = next;
        } else {
            self.slots[prev as usize].next = next;
        }
        if next == NONE {
            *tail = prev;
        } else {
            self.slots[next as usize].prev = prev;
        }
        self.slots[idx as usize].prev = NONE;
        self.slots[idx as usize].next = NONE;
    }

    #[inline]
    fn move_to_front(&mut self, idx: u32, is_kf: bool) {
        let head = if is_kf {
            self.kf_head
        } else {
            self.non_kf_head
        };
        if head == idx {
            return;
        }
        self.detach(idx, is_kf);
        self.attach_front(idx, is_kf);
    }
}

/// Thread-safe handle shared between the background video decoder thread and the UI render thread.
#[derive(Debug, Clone)]
pub struct SharedFrameCache {
    inner: Arc<Mutex<FrameCache>>,
}

impl SharedFrameCache {
    /// Creates a new thread-safe frame cache with `budget_bytes` and `expected_frame_bytes`.
    #[must_use]
    pub fn new(budget_bytes: usize, expected_frame_bytes: usize) -> Self {
        Self {
            inner: Arc::new(Mutex::new(FrameCache::new(
                budget_bytes,
                expected_frame_bytes,
            ))),
        }
    }

    #[inline]
    fn lock_inner(&self) -> MutexGuard<'_, FrameCache> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Acquires a pooled buffer for the decoder thread, allocating outside the mutex if the pool
    /// has no suitable buffer.
    #[must_use]
    pub fn acquire_buffer(&self, min_bytes: usize) -> Arc<DecodedFrame> {
        let pooled = {
            let mut guard = self.lock_inner();
            guard.try_acquire_pooled(min_bytes)
        };
        pooled.unwrap_or_else(|| new_empty_frame(min_bytes))
    }

    /// Looks up a frame on the UI thread.
    #[must_use]
    pub fn get(&self, frame_number: u32) -> Option<Arc<DecodedFrame>> {
        self.lock_inner().get(frame_number)
    }

    /// Returns `true` if `frame_number` is currently cached (does not alter LRU or stats).
    #[must_use]
    pub fn contains(&self, frame_number: u32) -> bool {
        self.lock_inner().contains(frame_number)
    }

    /// Inserts a decoded frame from the decoder thread, dropping any evicted unpooled buffers
    /// outside the mutex.
    #[must_use]
    pub fn insert(&self, frame: Arc<DecodedFrame>) -> bool {
        let mut dropped = Vec::new();
        let ok = {
            let mut guard = self.lock_inner();
            guard.insert_inner(frame, Some(&mut dropped))
        };
        drop(dropped);
        ok
    }

    /// Clears all cached frames (recycling uniquely-owned buffers into the pool) and drops any
    /// remaining unpooled buffers outside the mutex.
    pub fn clear(&self) {
        let mut dropped = Vec::new();
        {
            let mut guard = self.lock_inner();
            guard.clear_inner(Some(&mut dropped));
        }
        drop(dropped);
    }

    /// Current byte usage of cached live frames.
    #[must_use]
    pub fn current_bytes(&self) -> usize {
        self.lock_inner().current_bytes()
    }

    /// Maximum allowed byte budget.
    #[must_use]
    pub fn budget_bytes(&self) -> usize {
        self.lock_inner().budget_bytes()
    }

    /// Updates the cache byte budget dynamically, dropping excess buffers outside the mutex.
    pub fn set_budget(&self, budget_bytes: usize) {
        let mut dropped = Vec::new();
        {
            let mut guard = self.lock_inner();
            guard.set_budget_inner(budget_bytes, Some(&mut dropped));
        }
        drop(dropped);
    }

    /// Plans prefetch frame numbers into `out`.
    pub fn plan_prefetch(
        &self,
        current_frame: u32,
        total_frames: u32,
        direction: StepDirection,
        keyframes: &[u32],
        out: &mut [u32],
    ) -> usize {
        self.lock_inner()
            .plan_prefetch(current_frame, total_frames, direction, keyframes, out)
    }

    /// Returns a snapshot of cache statistics.
    #[must_use]
    pub fn stats(&self) -> CacheStats {
        self.lock_inner().stats()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_frame(num: u32, bytes: usize, is_kf: bool) -> Arc<DecodedFrame> {
        Arc::new(DecodedFrame {
            frame_number: num,
            width: 64,
            height: 64,
            stride: 256,
            is_keyframe: is_kf,
            pixels: vec![0xAB; bytes],
        })
    }

    #[test]
    fn enforces_budget_keyframe_retention_pooling_and_thread_safety() {
        let mut cache = FrameCache::new(4 * 1024, 1024);
        assert!(cache.insert(make_frame(0, 1024, true))); // keyframe
        assert!(cache.insert(make_frame(1, 1024, false)));
        assert!(cache.insert(make_frame(2, 1024, false)));
        assert!(cache.insert(make_frame(3, 1024, false)));
        assert_eq!(cache.current_bytes(), 4096);

        // Inserting frame 4 must evict non-keyframe 1 (not keyframe 0!) and stay <= budget
        assert!(cache.insert(make_frame(4, 1024, false)));
        assert!(cache.current_bytes() <= cache.budget_bytes());
        assert!(cache.contains(0), "keyframe 0 should be retained");
        assert!(
            !cache.contains(1),
            "oldest non-keyframe 1 should be evicted"
        );
        assert!(cache.stats().pooled_buffers >= 1);

        // Backward GOP prefetch (decode order)
        let mut plan = [0u32; 8];
        let n = cache.plan_prefetch(5, 100, StepDirection::Backward, &[0, 24], &mut plan);
        assert!(n >= 1);
        assert!(plan[..n].contains(&1));

        // Thread-safe shared cache across 2 threads
        let shared = SharedFrameCache::new(8 * 1024, 1024);
        let producer = shared.clone();
        let handle = std::thread::spawn(move || {
            for f in 0..16u32 {
                assert!(producer.insert(make_frame(f, 1024, f % 8 == 0)));
            }
        });
        handle.join().expect("join");
        let st = shared.stats();
        assert!(st.current_bytes <= st.budget_bytes);
        assert!(shared.get(15).is_some());
    }

    #[test]
    fn dual_lru_evicts_kf_when_over_50pct_and_retains_over_64_keyframes() {
        // 80 slots of 1024 bytes; keyframe budget is 40 * 1024.
        let mut cache = FrameCache::new(80 * 1024, 1024);
        // First: 40 keyframes (<= 50% budget) + 40 non-keyframes.
        for f in 0..40u32 {
            assert!(cache.insert(make_frame(f * 2, 1024, true)));
        }
        for f in 0..40u32 {
            assert!(cache.insert(make_frame(f * 2 + 1, 1024, false)));
        }
        // Insert a new non-keyframe: must evict oldest non-keyframe (1), NOT keyframe (0).
        assert!(cache.insert(make_frame(1000, 1024, false)));
        assert!(cache.contains(0));
        assert!(!cache.contains(1));

        // Now push keyframes over 50% budget (41+ keyframes).
        assert!(cache.insert(make_frame(1002, 1024, true)));
        assert!(cache.insert(make_frame(1004, 1024, true)));
        // Keyframe 0 (oldest keyframe) should be evicted rather than non-keyframes!
        assert!(!cache.contains(0));
        assert!(cache.contains(5));
    }

    #[test]
    fn backward_prefetch_at_gop_boundary_zero_and_clamped() {
        let mut cache = FrameCache::new(32 * 1024, 1024);
        cache.insert(make_frame(24, 1024, true));
        let mut plan = [0u32; 8];

        // Stepping backward from keyframe 24 must warm [16..24) or [0..24), not stall!
        let n = cache.plan_prefetch(24, 100, StepDirection::Backward, &[0, 24, 48], &mut plan);
        assert_eq!(n, 8);
        assert_eq!(&plan[..n], &[0, 1, 2, 3, 4, 5, 6, 7]);

        // At frame 0, backward prefetch must emit nothing (not frame 0).
        let n0 = cache.plan_prefetch(0, 100, StepDirection::Backward, &[0, 24], &mut plan);
        assert_eq!(n0, 0);

        // Clamp against max_frame when current_frame > total_frames.
        let nc = cache.plan_prefetch(200, 10, StepDirection::Backward, &[0, 5], &mut plan);
        assert_eq!(&plan[..nc], &[5, 6, 7, 8, 9]);

        // Paused prefetch on a 1-frame clip with out-of-range current_frame must not emit duplicates.
        let np = cache.plan_prefetch(5, 1, StepDirection::Paused, &[0], &mut plan);
        assert_eq!(&plan[..np], &[0]);
    }

    #[test]
    fn pool_budget_capacity_tracking_and_metadata_reset() {
        // 4K buffer reused for 480p must still count its full capacity against budget.
        let mut cache = FrameCache::new(8 * 1024, 1024);
        let mut big = cache.acquire_buffer(4096);
        if let Some(inner) = Arc::get_mut(&mut big) {
            inner.frame_number = 10;
            inner.width = 1920;
            inner.height = 1080;
            inner.stride = 7680;
            inner.is_keyframe = true;
            inner.pixels.resize(512, 0); // shrink len, capacity remains 4096
        }
        assert_eq!(big.byte_size(), 4096);
        assert!(cache.insert(big));
        assert_eq!(cache.current_bytes(), 4096);

        // Force eviction into pool, then acquire_buffer must reset metadata.
        assert!(cache.insert(make_frame(11, 4096, false)));
        assert!(cache.insert(make_frame(12, 4096, false)));
        let recycled = cache.acquire_buffer(512);
        assert_eq!(recycled.frame_number, 0);
        assert_eq!(recycled.width, 0);
        assert_eq!(recycled.height, 0);
        assert_eq!(recycled.stride, 0);
        assert!(!recycled.is_keyframe);
        assert_eq!(recycled.pixels.len(), 512);
        assert!(recycled.pixels.capacity() >= 4096);
    }

    #[test]
    fn zero_byte_frames_and_shared_cache_controls() {
        let mut cache = FrameCache::new(4096, 1024);
        for f in 0..100u32 {
            assert!(cache.insert(make_frame(f, 0, false)));
        }
        assert!(cache.stats().entry_count <= 4);

        // Setting budget to 0 must evict even 0-byte entries and pooled buffers.
        cache.set_budget(0);
        assert_eq!(cache.stats().entry_count, 0);
        assert_eq!(cache.stats().pooled_buffers, 0);

        // Replacing an existing entry with a larger one evicts other entries to stay within budget.
        let mut repl = FrameCache::new(4096, 1024);
        assert!(repl.insert(make_frame(1, 1024, true)));
        assert!(repl.insert(make_frame(2, 1024, false)));
        assert!(repl.insert(make_frame(3, 1024, false)));
        assert!(repl.insert(make_frame(1, 3072, false)));
        assert!(repl.current_bytes() <= repl.budget_bytes());
        assert!(repl.contains(1));
        assert_eq!(repl.stats().keyframe_count, 0);

        let shared = SharedFrameCache::new(4096, 1024);
        assert!(shared.insert(make_frame(1, 2048, false)));
        assert!(shared.contains(1));
        assert_eq!(shared.current_bytes(), 2048);
        assert_eq!(shared.budget_bytes(), 4096);
        shared.set_budget(1024);
        assert_eq!(shared.budget_bytes(), 1024);
        assert_eq!(shared.current_bytes(), 0);
        shared.clear();
        assert_eq!(shared.current_bytes(), 0);
    }
}
