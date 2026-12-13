//! [UPGRADE] Regression fixtures for clip exports. No real user files or audio devices.
use super::*;
use crate::media::{ClipFrameReader, ClipSourceSpec};

struct TestReader {
    available: usize,
    byte_stride: usize,
    overreport: bool,
}

impl ClipFrameReader for TestReader {
    fn spec(&self) -> ClipSourceSpec {
        ClipSourceSpec {
            sample_rate: 48_000,
            channels: 2,
            bits_per_sample: 16,
            bytes_per_sample: 2,
            is_float: false,
            num_samples: 48_000,
        }
    }

    fn seek(&mut self, start: u64) -> Result<(), String> {
        assert_eq!(start, 0);
        Ok(())
    }

    fn read_frames(&mut self, frames: usize, out: &mut Vec<u8>) -> Result<usize, String> {
        let got = if self.overreport {
            frames + 1
        } else {
            frames.min(self.available).min(6_000)
        };
        self.available -= got;
        out.resize(got * self.byte_stride, 7);
        Ok(got)
    }
}

#[test]
fn incomplete_or_invalid_clip_does_not_replace_destination() {
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("clip.wav");
    std::fs::write(&dest, b"previous export").unwrap();
    for (available, byte_stride, overreport) in [
        (0, 4, false),
        (12_000, 4, false),
        (48_000, 2, false),
        (48_000, 5, false),
        (48_000, 4, true),
    ] {
        let mut reader = TestReader {
            available,
            byte_stride,
            overreport,
        };
        assert!(write_clip_reader_wav(&dest, &mut reader, 0, 1_000).is_err());
        assert_eq!(std::fs::read(&dest).unwrap(), b"previous export");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}

#[test]
fn short_but_progressing_clip_reads_write_every_sample() {
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("clip.wav");
    let mut reader = TestReader {
        available: 48_000,
        byte_stride: 4,
        overreport: false,
    };
    write_clip_reader_wav(&dest, &mut reader, 0, 1_000).unwrap();
    let mut wav = hound::WavReader::open(&dest).unwrap();
    assert_eq!(wav.spec().channels, 2);
    assert_eq!(wav.duration(), 48_000);
    assert!(wav.samples::<i16>().all(|sample| sample.unwrap() == 0x0707));
}

struct ShortMono;

impl AudioProvider for ShortMono {
    fn sample_rate(&self) -> u32 {
        48_000
    }
    fn channels(&self) -> u16 {
        1
    }
    fn duration_ms(&self) -> i64 {
        1_000
    }
    fn read_mono_i16(&self, start: usize, count: usize, out: &mut Vec<i16>) {
        out.resize(count.min(12_000usize.saturating_sub(start)), 7);
    }
    fn query_peaks_into(&self, _: i64, _: i64, _: usize, _: &mut Vec<audio_peaks::PeakBucket>) {}
}

#[test]
fn short_mono_is_not_silently_padded_in_sync_or_background_export() {
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("clip.wav");
    std::fs::write(&dest, b"previous export").unwrap();
    assert!(export_audio_clip_to_wav(&dest, &ShortMono, 0, 1_000).is_err());
    let cancel = Arc::new(AtomicBool::new(false));
    assert!(prepare_export_job_work(&ShortMono, &dest, 0, 1_000, &cancel).is_err());
    assert_eq!(std::fs::read(&dest).unwrap(), b"previous export");
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[test]
fn cancelled_export_cannot_publish_over_a_newer_job() {
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("clip.wav");
    let old_cancel = AtomicBool::new(false);
    let gate = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        let old = scope.spawn(|| {
            let spec = hound::WavSpec {
                channels: 1,
                sample_rate: 48_000,
                bits_per_sample: 16,
                sample_format: hound::SampleFormat::Int,
            };
            write_wav_atomic(&dest, spec, &old_cancel, |writer| {
                writer.write_sample(1i16).unwrap();
                gate.wait();
                gate.wait();
                Ok(())
            })
        });
        gate.wait();
        old_cancel.store(true, Ordering::Release);
        let current = write_mono_samples_wav(&dest, 48_000, &[2], &AtomicBool::new(false));
        gate.wait();
        current.unwrap();
        assert!(old.join().unwrap().is_err());
    });
    let mut wav = hound::WavReader::open(&dest).unwrap();
    assert_eq!(wav.duration(), 1);
    assert_eq!(wav.samples::<i16>().next().unwrap().unwrap(), 2);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}
