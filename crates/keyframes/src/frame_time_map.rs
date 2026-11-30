//! Presentation maps shared by the packet and verification passes.

/// Frame PTS and duration in integer nanoseconds on the container timeline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrameTimeMap {
    pub pts_ns: Vec<i64>,
    pub keyframes: Vec<usize>,
    pub duration_ns: i64,
}

impl FrameTimeMap {
    /// Whether all frame numbers, timestamps and keyframes agree.
    #[must_use]
    pub fn agrees_with(&self, verified: &Self) -> bool {
        self.pts_ns == verified.pts_ns
            && self.keyframes == verified.keyframes
            && self.duration_ns == verified.duration_ns
    }

    /// Keep the old slot at the same PTS where possible. The caller supplies the
    /// fallback from the existing exact timecode conversion.
    #[must_use]
    pub fn remap(&self, old_frame: usize, pts_ns: i64, fallback_frame: usize) -> usize {
        if self.pts_ns.get(old_frame) == Some(&pts_ns) {
            return old_frame;
        }
        if let Some(frame) = self.pts_ns.iter().rposition(|&pts| pts == pts_ns) {
            return frame;
        }
        fallback_frame.min(self.pts_ns.len().saturating_sub(1))
    }
}

#[cfg(test)]
mod tests {
    use super::FrameTimeMap;

    #[test]
    fn remaps_pts_after_an_inserted_frame() {
        let packet = FrameTimeMap {
            pts_ns: vec![0, 40, 80],
            keyframes: vec![0],
            duration_ns: 120,
        };
        let verified = FrameTimeMap {
            pts_ns: vec![0, 20, 40, 80],
            keyframes: vec![0],
            duration_ns: 120,
        };
        assert!(!packet.agrees_with(&verified));
        assert_eq!(verified.remap(1, 40, 1), 2);
        assert_eq!(verified.remap(1, 42, 2), 2);
    }
}
