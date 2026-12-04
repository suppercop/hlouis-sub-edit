//! Priority audio scrub request coalescer and playback-start wait policy.
//!
//! Pure logic consumed by the native dual-decoder audio worker so random seeks
//! decode a small window around the playhead/scrub target without disturbing the
//! sequential exact decoder.

#![forbid(unsafe_code)]

use std::time::Duration;

/// A priority decode request centered on `center_block` with asymmetric radii.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PriorityRequest {
    pub center_block: usize,
    pub radius_before: usize,
    pub radius_after: usize,
}

impl PriorityRequest {
    /// Creates a request around `center_block`.
    #[inline]
    #[must_use]
    pub const fn new(center_block: usize, radius_before: usize, radius_after: usize) -> Self {
        Self {
            center_block,
            radius_before,
            radius_after,
        }
    }
}

/// Half-open block range `[start_block, end_block_exclusive)` to decode on demand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlockWindow {
    pub start_block: usize,
    pub end_block_exclusive: usize,
}

impl BlockWindow {
    /// Number of blocks in this window.
    #[inline]
    #[must_use]
    pub const fn len(self) -> usize {
        self.end_block_exclusive.saturating_sub(self.start_block)
    }

    /// Whether the window contains no blocks.
    #[inline]
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.end_block_exclusive <= self.start_block
    }

    /// Iterator over block indices in this window.
    #[inline]
    #[must_use]
    pub const fn range(self) -> std::ops::Range<usize> {
        self.start_block..self.end_block_exclusive
    }
}

/// Coalesces bursts of scrub/playhead requests so only the latest target is decoded.
#[derive(Debug, Default, Clone)]
pub struct PriorityCoalescer {
    pending: Option<PriorityRequest>,
    generation: u64,
}

impl PriorityCoalescer {
    /// Creates an empty coalescer.
    #[inline]
    #[must_use]
    pub const fn new() -> Self {
        Self {
            pending: None,
            generation: 0,
        }
    }

    /// Latest submitted generation number.
    #[inline]
    #[must_use]
    pub const fn generation(&self) -> u64 {
        self.generation
    }

    /// Whether an unconsumed request is waiting.
    #[inline]
    #[must_use]
    pub const fn has_pending(&self) -> bool {
        self.pending.is_some()
    }

    /// Submits a new priority request, superseding any unconsumed older request.
    #[inline]
    pub fn submit(&mut self, request: PriorityRequest) -> u64 {
        self.generation = self.generation.wrapping_add(1);
        self.pending = Some(request);
        self.generation
    }

    /// Returns `true` if a newer request has superseded `generation`.
    #[inline]
    #[must_use]
    pub const fn is_stale(&self, generation: u64) -> bool {
        self.generation != generation
    }

    /// Consumes the latest pending request, clamps to `total_blocks`, and trims
    /// leading/trailing blocks that are already present in the cache.
    ///
    /// Returns `None` if nothing is pending or every block in the clamped window
    /// is already cached.
    #[inline]
    pub fn take_window(
        &mut self,
        total_blocks: usize,
        mut is_present: impl FnMut(usize) -> bool,
    ) -> Option<(u64, BlockWindow)> {
        let req = self.pending.take()?;
        if total_blocks == 0 {
            return None;
        }
        let center = req.center_block.min(total_blocks - 1);
        let mut start = center.saturating_sub(req.radius_before);
        // `center <= total_blocks - 1 < usize::MAX`, so `center + 1` cannot overflow.
        let mut end = (center + 1)
            .saturating_add(req.radius_after)
            .min(total_blocks);

        while start < end && is_present(start) {
            start += 1;
        }
        while end > start && is_present(end - 1) {
            end -= 1;
        }
        if start >= end {
            return None;
        }
        Some((
            self.generation,
            BlockWindow {
                start_block: start,
                end_block_exclusive: end,
            },
        ))
    }
}

/// Decision returned by [`PlayStartWaitPolicy::decide`] when starting playback at a target frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlayStartDecision {
    /// Target block is already cached: start audio output immediately.
    PlayNow,
    /// Target block is empty: enqueue a priority decode and wait up to `max_wait`.
    WaitForBlock {
        block: usize,
        request: PriorityRequest,
        max_wait: Duration,
    },
    /// Target frame is outside `[0, total_frames)`.
    OutOfRange,
}

/// Policy controlling whether playback waits briefly for an uncached starting block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlayStartWaitPolicy {
    pub max_wait: Duration,
    pub radius_before: usize,
    pub radius_after: usize,
}

impl Default for PlayStartWaitPolicy {
    fn default() -> Self {
        Self {
            max_wait: Duration::from_millis(50),
            radius_before: 1,
            radius_after: 3,
        }
    }
}

#[inline]
fn frame_to_block_index(frame: u64, block_frames: usize) -> usize {
    let bf = block_frames.max(1);
    let idx = if bf.is_power_of_two() {
        frame >> bf.trailing_zeros()
    } else {
        frame / u64::try_from(bf).unwrap_or(1)
    };
    usize::try_from(idx).unwrap_or(usize::MAX)
}

impl PlayStartWaitPolicy {
    /// Builds a [`PriorityRequest`] centered on the block containing `start_frame`.
    #[inline]
    #[must_use]
    pub fn request_for_frame(&self, start_frame: u64, block_frames: usize) -> PriorityRequest {
        let block = frame_to_block_index(start_frame, block_frames);
        PriorityRequest::new(block, self.radius_before, self.radius_after)
    }

    /// Decides whether playback at `start_frame` can start immediately or should wait
    /// briefly for a priority seek-decode of the starting block.
    #[inline]
    #[must_use]
    pub fn decide(
        &self,
        start_frame: u64,
        total_frames: u64,
        block_frames: usize,
        has_block: impl FnOnce(usize) -> bool,
    ) -> PlayStartDecision {
        if total_frames == 0 || start_frame >= total_frames || block_frames == 0 {
            return PlayStartDecision::OutOfRange;
        }
        let block = frame_to_block_index(start_frame, block_frames);
        if has_block(block) {
            PlayStartDecision::PlayNow
        } else {
            PlayStartDecision::WaitForBlock {
                block,
                request: PriorityRequest::new(block, self.radius_before, self.radius_after),
                max_wait: self.max_wait,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coalescer_supersedes_old_requests_and_trims_present_edges() {
        let mut c = PriorityCoalescer::new();
        let g1 = c.submit(PriorityRequest::new(5, 1, 2));
        let g2 = c.submit(PriorityRequest::new(20, 1, 3));
        assert!(c.is_stale(g1));
        assert!(!c.is_stale(g2));

        // Blocks 19 and 23 already present -> trimmed to [20, 23).
        let (generation, win) = c
            .take_window(30, |b| b == 19 || b == 23)
            .expect("missing window");
        assert_eq!(generation, g2);
        assert_eq!(
            win,
            BlockWindow {
                start_block: 20,
                end_block_exclusive: 23,
            }
        );
        assert!(!c.has_pending());
        assert_eq!(c.take_window(30, |_| false), None);
    }

    #[test]
    fn coalescer_returns_none_when_entire_window_is_present() {
        let mut c = PriorityCoalescer::new();
        c.submit(PriorityRequest::new(10, 2, 2));
        assert_eq!(c.take_window(20, |_| true), None);
    }

    #[test]
    fn coalescer_handles_zero_blocks_and_saturating_radii() {
        let mut c = PriorityCoalescer::new();
        c.submit(PriorityRequest::new(5, 1, 1));
        assert_eq!(c.take_window(0, |_| false), None);
        assert!(!c.has_pending());

        c.submit(PriorityRequest::new(usize::MAX, usize::MAX, usize::MAX));
        let (_, win) = c.take_window(10, |_| false).expect("clamped window");
        assert_eq!(
            win,
            BlockWindow {
                start_block: 0,
                end_block_exclusive: 10,
            }
        );
        assert_eq!(win.len(), 10);
        assert!(!win.is_empty());
        assert_eq!(win.range(), 0..10);
    }

    #[test]
    fn play_start_wait_policy_decides_play_wait_or_out_of_range() {
        let policy = PlayStartWaitPolicy::default();
        assert_eq!(
            policy.decide(100, 100, 65_536, |_| true),
            PlayStartDecision::OutOfRange
        );
        assert_eq!(
            policy.decide(0, 100, 0, |_| true),
            PlayStartDecision::OutOfRange
        );
        assert_eq!(
            policy.decide(70_000, 200_000, 65_536, |b| b == 1),
            PlayStartDecision::PlayNow
        );
        assert_eq!(
            policy.decide(131_072, 300_000, 65_536, |_| false),
            PlayStartDecision::WaitForBlock {
                block: 2,
                request: PriorityRequest::new(2, 1, 3),
                max_wait: Duration::from_millis(50),
            }
        );
        // Non-power-of-two block size.
        assert_eq!(
            policy.request_for_frame(250, 100),
            PriorityRequest::new(2, 1, 3)
        );
    }
    #[test]
    fn low_latency_play_start_policy_skips_lookbehind() {
        let policy = PlayStartWaitPolicy {
            max_wait: Duration::from_millis(12),
            radius_before: 0,
            radius_after: 1,
        };
        assert_eq!(
            policy.decide(131_072, 300_000, 65_536, |_| false),
            PlayStartDecision::WaitForBlock {
                block: 2,
                request: PriorityRequest::new(2, 0, 1),
                max_wait: Duration::from_millis(12),
            }
        );
    }
}
