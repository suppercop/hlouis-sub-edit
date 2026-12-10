use super::{
    ColorImage, ColorLut, RealtimeSpectrumRenderer, SpectrumViewportSpec, TextureCacheKey,
    TilePcmReader,
};
use spectrum::SpectrumQuality;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex};

const COARSE_FIRST_MIN_W: usize = 600;
const COARSE_FIRST_STRIDE: usize = 4;

pub(super) struct Job {
    pub key: TextureCacheKey,
    pub spec: SpectrumViewportSpec,
    pub reader: TilePcmReader,
    pub lut: ColorLut,
    pub quality: SpectrumQuality,
    pub cutoff_hz: f32,
    pub calibrate: bool,
    /// When `true` on wide viewports (`width_px > 600`), emit a 4x coarse preview immediately
    /// before refining to full resolution (aborting the full pass if a newer job arrives).
    pub coarse_first: bool,
}

pub(super) struct SpectrumResult {
    pub key: TextureCacheKey,
    pub image: ColorImage,
    pub current: bool,
}

type WorkerOutput = (u64, TextureCacheKey, ColorImage, bool);

struct Connection {
    tx: Sender<(u64, Job)>,
    rx: Receiver<WorkerOutput>,
    recycle_pool: Arc<Mutex<Vec<Vec<egui::Color32>>>>,
}

fn push_recycled_color_buf(pool: &Mutex<Vec<Vec<egui::Color32>>>, mut buf: Vec<egui::Color32>) {
    if buf.capacity() == 0 {
        return;
    }
    if let Ok(mut guard) = pool.try_lock()
        && guard.len() < 2
    {
        buf.clear();
        guard.push(buf);
    }
}

fn pop_recycled_color_buf(
    pool: &Mutex<Vec<Vec<egui::Color32>>>,
    needed_cap: usize,
) -> Vec<egui::Color32> {
    if let Ok(mut guard) = pool.try_lock()
        && let Some(mut buf) = guard.pop()
    {
        buf.clear();
        if buf.capacity() < needed_cap {
            buf.reserve(needed_cap.saturating_sub(buf.capacity()));
        }
        return buf;
    }
    Vec::with_capacity(needed_cap)
}

/// One in-flight viewport is enough. Intermediate decode updates and scroll positions coalesce.
#[derive(Default)]
pub(super) struct SpectrumWorker {
    connection: Option<Connection>,
    pending: bool,
    revision: u64,
    min_valid_revision: u64,
    latest_revision: Arc<AtomicU64>,
    publish_lock: Arc<Mutex<u64>>,
    requested_key: Option<TextureCacheKey>,
    displayed: Option<TextureCacheKey>,
    failed: bool,
}

impl SpectrumWorker {
    pub fn invalidate(&mut self) {
        self.revision = self.revision.wrapping_add(1);
        self.latest_revision.store(self.revision, Ordering::Release);
        self.min_valid_revision = self.revision;
        if let Ok(mut rev_guard) = self.publish_lock.lock() {
            *rev_guard = self.revision;
            if let Some(conn) = &self.connection {
                while let Ok(stale) = conn.rx.try_recv() {
                    push_recycled_color_buf(&conn.recycle_pool, stale.2.pixels);
                }
            }
        }
        self.pending = false;
        self.requested_key = None;
    }

    pub fn forget_displayed(&mut self) {
        self.displayed = None;
    }

    pub fn available(&self) -> bool {
        !self.failed
    }

    pub fn displays(&self, key: TextureCacheKey) -> bool {
        self.displayed == Some(key)
    }

    pub fn displayed_key(&self) -> Option<TextureCacheKey> {
        self.displayed
    }

    #[cfg(test)]
    pub fn busy(&self) -> bool {
        self.pending
    }

    pub fn busy_for(&self, key: TextureCacheKey) -> bool {
        self.pending && self.requested_key == Some(key)
    }

    /// Drains any completed results from the background worker, returning the most recent one
    /// even if the viewport has scrolled slightly in the meantime so the UI can slide the
    /// rendered texture smoothly instead of flashing blank.
    pub fn poll_latest(&mut self) -> Option<SpectrumResult> {
        // Serialize against the worker's send+repaint section so any result observed here
        // has already finished invoking `ctx.request_repaint()`, preventing races where a
        // repaint fires after the consumer already drained the result (B39).
        let _publish_guard = self.publish_lock.lock().ok();
        let conn = self.connection.as_ref()?;
        let rx = &conn.rx;
        let recycle_pool = &conn.recycle_pool;
        let mut latest: Option<WorkerOutput> = None;
        loop {
            match rx.try_recv() {
                Ok(item) => {
                    if item.0 == self.revision {
                        self.pending = !item.3;
                        if item.3 {
                            self.requested_key = None;
                        }
                    }
                    let delta = item.0.wrapping_sub(self.min_valid_revision);
                    if delta > 0 && delta < (1u64 << 63) {
                        if let Some(prev) = latest.replace(item) {
                            push_recycled_color_buf(recycle_pool, prev.2.pixels);
                        }
                    } else {
                        push_recycled_color_buf(recycle_pool, item.2.pixels);
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.pending = false;
                    self.requested_key = None;
                    self.connection = None;
                    self.failed = true;
                    break;
                }
            }
        }
        let (revision, rendered_key, image, is_final) = latest?;
        self.displayed = Some(rendered_key);
        Some(SpectrumResult {
            key: rendered_key,
            image,
            current: is_final && revision == self.revision,
        })
    }

    #[cfg(test)]
    pub fn poll(&mut self, key: TextureCacheKey) -> Option<SpectrumResult> {
        let res = self.poll_latest()?;
        (res.key == key).then_some(res)
    }

    pub fn request(&mut self, job: Job, ctx: &egui::Context) {
        if self.failed
            || job.spec.width_px == 0
            || job.spec.height_px == 0
            || job.spec.width_px.checked_mul(job.spec.height_px).is_none()
        {
            return;
        }
        if self.connection.is_none() {
            let (tx, jobs) = mpsc::channel();
            let (results, rx) = mpsc::channel();
            let recycle_pool = Arc::new(Mutex::new(Vec::with_capacity(2)));
            let worker_ctx = ctx.clone();
            let latest_revision = Arc::clone(&self.latest_revision);
            let publish_lock = Arc::clone(&self.publish_lock);
            let worker_recycle = Arc::clone(&recycle_pool);
            if std::thread::Builder::new()
                .name("hlouis-spectrum-viewport".into())
                .spawn(move || {
                    run(
                        &jobs,
                        &results,
                        &worker_ctx,
                        &latest_revision,
                        &publish_lock,
                        &worker_recycle,
                    );
                })
                .is_err()
            {
                self.failed = true;
                ctx.request_repaint();
                return;
            }
            self.connection = Some(Connection {
                tx,
                rx,
                recycle_pool,
            });
        }
        self.revision = self.revision.wrapping_add(1);
        self.latest_revision.store(self.revision, Ordering::Release);
        if let Ok(mut rev_guard) = self.publish_lock.lock() {
            *rev_guard = self.revision;
        }
        let key = job.key;
        self.pending = self
            .connection
            .as_ref()
            .is_some_and(|connection| connection.tx.send((self.revision, job)).is_ok());
        if self.pending {
            self.requested_key = Some(key);
        } else {
            self.requested_key = None;
            self.connection = None;
            self.failed = true;
            ctx.request_repaint();
        }
    }
}

fn render_spec(
    renderer: &mut RealtimeSpectrumRenderer,
    spec: SpectrumViewportSpec,
    job: &Job,
    pixels: &mut Vec<theme::Rgba8>,
    pcm: &mut Vec<i16>,
    recycle_pool: &Mutex<Vec<Vec<egui::Color32>>>,
) -> Option<ColorImage> {
    let pixel_count = spec.width_px.checked_mul(spec.height_px)?;
    if pixel_count == 0 {
        return None;
    }
    // Always fill with the background color so an early return in `render_columns_range_with`
    // (e.g. `sample_rate == 0`) can never expose stale pixels from a previous job.
    pixels.clear();
    pixels.resize(pixel_count, job.lut.normal[0]);
    pcm.clear();
    let mut pcm_start = 0usize;
    renderer.render_columns_range_with(
        spec,
        0..spec.width_px,
        &job.lut,
        |sample, count, out| {
            // Reuse overlapping FFT windows inside a job. A fresh job rereads PCM
            // so an Exact block can replace a previous Provisional or empty block.
            if sample < pcm_start
                || sample.saturating_add(count) > pcm_start.saturating_add(pcm.len())
            {
                pcm_start = sample;
                (job.reader)(sample, count.max(8_192), pcm);
            }
            let offset = sample.saturating_sub(pcm_start);
            out.clear();
            if offset < pcm.len() {
                let end = offset.saturating_add(count).min(pcm.len());
                out.extend_from_slice(&pcm[offset..end]);
            }
        },
        pixels,
    );
    let mut out_pixels = pop_recycled_color_buf(recycle_pool, pixel_count);
    out_pixels.extend(
        pixels
            .iter()
            .map(|c| egui::Color32::from_rgb(c.r, c.g, c.b)),
    );
    Some(ColorImage {
        size: [spec.width_px, spec.height_px],
        source_size: egui::Vec2::new(spec.width_px as f32, spec.height_px as f32),
        pixels: out_pixels,
    })
}

fn run(
    jobs: &Receiver<(u64, Job)>,
    results: &Sender<WorkerOutput>,
    ctx: &egui::Context,
    latest_revision: &AtomicU64,
    publish_lock: &Mutex<u64>,
    recycle_pool: &Mutex<Vec<Vec<egui::Color32>>>,
) {
    let mut renderer_fft = SpectrumQuality::Better.fft_size();
    let mut renderer = RealtimeSpectrumRenderer::new(renderer_fft);
    let mut pixels = Vec::new();
    let mut pcm = Vec::new();
    let mut next_job: Option<(u64, Job)> = None;
    loop {
        let mut current = match next_job.take() {
            Some(job) => job,
            None => match jobs.recv() {
                Ok(job) => job,
                Err(_) => return,
            },
        };
        // Coalesce any queued viewport updates so only the latest job is rendered.
        while let Ok(newer) = jobs.try_recv() {
            current = newer;
        }
        let (revision, job) = current;
        if latest_revision.load(Ordering::Acquire) != revision {
            continue;
        }
        let want_fft = job.quality.fft_size();
        if renderer_fft != want_fft {
            renderer = RealtimeSpectrumRenderer::new(want_fft);
            renderer_fft = want_fft;
        }
        let _trace = perf_metrics::frame_trace::span("worker.spectrum_fft");
        let spec = job.spec;
        if job.calibrate {
            renderer.reset_calibration();
        }
        renderer.set_cutoff_hz(job.cutoff_hz);

        // On first paint of wide viewports, emit a 4x coarse preview immediately so the user
        // sees the spectrum ~4x sooner while progressive decode is still running.
        if job.coarse_first && spec.width_px > COARSE_FIRST_MIN_W && spec.sample_rate > 0 {
            let coarse_spec = SpectrumViewportSpec {
                width_px: spec.width_px.div_ceil(COARSE_FIRST_STRIDE),
                ..spec
            };
            if let Some(coarse_img) = render_spec(
                &mut renderer,
                coarse_spec,
                &job,
                &mut pixels,
                &mut pcm,
                recycle_pool,
            ) {
                if let Ok(rev_guard) = publish_lock.lock() {
                    if *rev_guard != revision {
                        push_recycled_color_buf(recycle_pool, coarse_img.pixels);
                        continue;
                    }
                    if results
                        .send((revision, job.key, coarse_img, false))
                        .is_err()
                    {
                        return;
                    }
                    ctx.request_repaint();
                } else {
                    return;
                }
            }
            // If a newer job already arrived (e.g. more decoded audio or scroll), skip the stale
            // full-res pass and service the latest request immediately.
            if let Ok(newer) = jobs.try_recv() {
                next_job = Some(newer);
                continue;
            }
            if latest_revision.load(Ordering::Acquire) != revision {
                continue;
            }
        }

        if latest_revision.load(Ordering::Acquire) != revision {
            continue;
        }
        let Some(image) = render_spec(
            &mut renderer,
            spec,
            &job,
            &mut pixels,
            &mut pcm,
            recycle_pool,
        ) else {
            continue;
        };
        if let Ok(rev_guard) = publish_lock.lock() {
            if *rev_guard != revision {
                push_recycled_color_buf(recycle_pool, image.pixels);
                continue;
            }
            if results.send((revision, job.key, image, true)).is_err() {
                return;
            }
            ctx.request_repaint();
        } else {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{SpectrumColorScheme, SpectrumFreqScale};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    fn dummy_key(width_px: usize, height_px: usize, sample_rate: u32) -> TextureCacheKey {
        TextureCacheKey {
            start_ms: 0,
            end_ms: 1_000,
            width_px,
            height_px,
            sample_rate,
            spectrum_mode: true,
            spectrum_scheme: SpectrumColorScheme::IcyBlue,
            freq_scale: SpectrumFreqScale::Linear,
            cutoff_hz_bits: 0.0_f32.to_bits(),
            v_zoom_bits: 1.0_f32.to_bits(),
            ms_per_px_bits: 10.0_f64.to_bits(),
            spectrum_quality: SpectrumQuality::Better.as_u8(),
            palette_rev: 1,
        }
    }

    fn dummy_lut() -> ColorLut {
        let palette = theme::palette(theme::ThemeSpec::Dark);
        ColorLut::build(SpectrumColorScheme::ThemePalette, &palette)
    }

    fn wait_result(worker: &mut SpectrumWorker, key: TextureCacheKey) -> Option<SpectrumResult> {
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if let Some(res) = worker.poll(key) {
                return Some(res);
            }
            if !worker.busy() {
                return None;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        None
    }

    #[test]
    fn zero_width_and_overflow_jobs_are_ignored_without_panicking() {
        let ctx = egui::Context::default();
        let mut worker = SpectrumWorker::default();
        let reader: TilePcmReader = Arc::new(|_, count, out| {
            out.clear();
            out.resize(count, 0);
        });
        let zero_spec = SpectrumViewportSpec {
            width_px: 0,
            height_px: 16,
            start_ms: 0,
            end_ms: 1_000,
            sample_rate: 48_000,
            v_zoom: 1.0,
            freq_scale: SpectrumFreqScale::Linear,
        };
        worker.request(
            Job {
                key: dummy_key(0, 16, 48_000),
                spec: zero_spec,
                reader: Arc::clone(&reader),
                lut: dummy_lut(),
                quality: SpectrumQuality::Better,
                cutoff_hz: 0.0,
                calibrate: true,
                coarse_first: false,
            },
            &ctx,
        );
        assert!(!worker.busy());
        assert!(worker.available());

        let overflow_spec = SpectrumViewportSpec {
            width_px: usize::MAX,
            height_px: 2,
            ..zero_spec
        };
        worker.request(
            Job {
                key: dummy_key(usize::MAX, 2, 48_000),
                spec: overflow_spec,
                reader,
                lut: dummy_lut(),
                quality: SpectrumQuality::Better,
                cutoff_hz: 0.0,
                calibrate: true,
                coarse_first: false,
            },
            &ctx,
        );
        assert!(!worker.busy());
        assert!(worker.available());
    }

    #[test]
    fn worker_panic_marks_failed_instead_of_respawn_loop() {
        let ctx = egui::Context::default();
        let mut worker = SpectrumWorker::default();
        let panicking_reader: TilePcmReader = Arc::new(|_, _, _| {
            panic!("simulated reader failure");
        });
        let key = dummy_key(16, 16, 48_000);
        let spec = SpectrumViewportSpec {
            width_px: 16,
            height_px: 16,
            start_ms: 0,
            end_ms: 1_000,
            sample_rate: 48_000,
            v_zoom: 1.0,
            freq_scale: SpectrumFreqScale::Linear,
        };
        worker.request(
            Job {
                key,
                spec,
                reader: panicking_reader,
                lut: dummy_lut(),
                quality: SpectrumQuality::Better,
                cutoff_hz: 0.0,
                calibrate: true,
                coarse_first: false,
            },
            &ctx,
        );
        assert!(wait_result(&mut worker, key).is_none());
        assert!(!worker.available());
        assert!(!worker.busy());
    }

    #[test]
    #[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)]
    fn zero_sample_rate_job_clears_previous_pixels() {
        let ctx = egui::Context::default();
        let mut worker = SpectrumWorker::default();
        let lut = dummy_lut();
        let bg = egui::Color32::from_rgb(lut.normal[0].r, lut.normal[0].g, lut.normal[0].b);
        // Broadband multi-tone signal so all frequency rows light up above background.
        let loud_reader: TilePcmReader = Arc::new(|start, count, out| {
            out.clear();
            out.extend((0..count).map(|i| {
                ((start + i).wrapping_mul(1_103_515_245).wrapping_add(12_345) >> 16) as i16
            }));
        });
        let key1 = dummy_key(16, 64, 48_000);
        worker.request(
            Job {
                key: key1,
                spec: SpectrumViewportSpec {
                    width_px: 16,
                    height_px: 64,
                    start_ms: 0,
                    end_ms: 1_000,
                    sample_rate: 48_000,
                    v_zoom: 1.4,
                    freq_scale: SpectrumFreqScale::Linear,
                },
                reader: Arc::clone(&loud_reader),
                lut: lut.clone(),
                quality: SpectrumQuality::Better,
                cutoff_hz: 0.0,
                calibrate: true,
                coarse_first: false,
            },
            &ctx,
        );
        let res1 = wait_result(&mut worker, key1).expect("job 1 result");
        assert!(res1.image.pixels.iter().any(|&p| p != bg));

        let key2 = dummy_key(16, 64, 0);
        worker.request(
            Job {
                key: key2,
                spec: SpectrumViewportSpec {
                    width_px: 16,
                    height_px: 64,
                    start_ms: 0,
                    end_ms: 1_000,
                    sample_rate: 0,
                    v_zoom: 1.4,
                    freq_scale: SpectrumFreqScale::Linear,
                },
                reader: loud_reader,
                lut,
                quality: SpectrumQuality::Better,
                cutoff_hz: 0.0,
                calibrate: false,
                coarse_first: false,
            },
            &ctx,
        );
        let res2 = wait_result(&mut worker, key2).expect("job 2 result");
        assert!(res2.image.pixels.iter().all(|&p| p == bg));
    }

    #[test]
    #[allow(clippy::cast_possible_truncation)]
    fn coarse_first_emits_preview_then_full_resolution() {
        let ctx = egui::Context::default();
        let mut worker = SpectrumWorker::default();
        let lut = dummy_lut();
        let reader: TilePcmReader = Arc::new(|start, count, out| {
            out.clear();
            out.extend((0..count).map(|i| (((start + i) as f32 * 0.1).sin() * 20_000.0) as i16));
        });
        let key = dummy_key(800, 64, 48_000);
        worker.request(
            Job {
                key,
                spec: SpectrumViewportSpec {
                    width_px: 800,
                    height_px: 64,
                    start_ms: 0,
                    end_ms: 1_000,
                    sample_rate: 48_000,
                    v_zoom: 1.4,
                    freq_scale: SpectrumFreqScale::Linear,
                },
                reader,
                lut,
                quality: SpectrumQuality::Better,
                cutoff_hz: 0.0,
                calibrate: true,
                coarse_first: true,
            },
            &ctx,
        );
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut got_final = false;
        while Instant::now() < deadline {
            if let Some(res) = worker.poll(key) {
                assert_eq!(res.image.size[1], 64);
                if res.current {
                    assert_eq!(res.image.size[0], 800);
                    got_final = true;
                    break;
                }
                assert_eq!(res.image.size[0], 200);
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(
            got_final,
            "coarse_first job must eventually emit final full-res image"
        );
        assert!(!worker.busy());
    }

    #[cfg(test)]
    fn start_blocked_job(
        worker: &mut SpectrumWorker,
        ctx: &egui::Context,
        key: TextureCacheKey,
        spec: SpectrumViewportSpec,
        calibrate: bool,
    ) -> Arc<(std::sync::Mutex<(bool, bool)>, std::sync::Condvar)> {
        use std::sync::{Condvar, Mutex};

        let gate = Arc::new((Mutex::new((false, false)), Condvar::new()));
        let gate_reader = Arc::clone(&gate);
        let slow_reader: TilePcmReader = Arc::new(move |_, count, out| {
            let (lock, cvar) = &*gate_reader;
            if let Ok(mut state) = lock.lock() {
                state.0 = true;
                cvar.notify_all();
                while !state.1 {
                    match cvar.wait_timeout(state, Duration::from_secs(2)) {
                        Ok((next, _)) => state = next,
                        Err(poisoned) => state = poisoned.into_inner().0,
                    }
                }
            }
            out.clear();
            out.resize(count, 0);
        });
        worker.request(
            Job {
                key,
                spec,
                reader: slow_reader,
                lut: dummy_lut(),
                quality: SpectrumQuality::Better,
                cutoff_hz: 0.0,
                calibrate,
                coarse_first: false,
            },
            ctx,
        );
        let (lock, cvar) = &*gate;
        if let Ok(mut state) = lock.lock() {
            let deadline = Instant::now() + Duration::from_secs(2);
            while !state.0 && Instant::now() < deadline {
                match cvar.wait_timeout(state, Duration::from_millis(50)) {
                    Ok((next, _)) => state = next,
                    Err(poisoned) => state = poisoned.into_inner().0,
                }
            }
            assert!(state.0, "worker must enter blocked reader");
        }
        gate
    }

    #[test]
    fn superseded_revision_skips_stale_result_and_repaint() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let ctx = egui::Context::default();
        let repaints = Arc::new(AtomicUsize::new(0));
        let repaints_cb = Arc::clone(&repaints);
        ctx.set_request_repaint_callback(move |_info| {
            repaints_cb.fetch_add(1, Ordering::Relaxed);
        });
        let mut worker = SpectrumWorker::default();
        let fast_reader: TilePcmReader = Arc::new(|_, count, out| {
            out.clear();
            out.resize(count, 0);
        });

        let mut key1 = dummy_key(16, 16, 48_000);
        key1.start_ms = 100;
        let mut key2 = dummy_key(16, 16, 48_000);
        key2.start_ms = 200;
        let spec = SpectrumViewportSpec {
            width_px: 16,
            height_px: 16,
            start_ms: 0,
            end_ms: 1_000,
            sample_rate: 48_000,
            v_zoom: 1.0,
            freq_scale: SpectrumFreqScale::Linear,
        };

        // 1. Start job1 and wait until the worker thread enters slow_reader.
        let gate = start_blocked_job(&mut worker, &ctx, key1, spec, true);

        // 2. Supersede job1 with job2 while job1 is still executing render_spec.
        worker.request(
            Job {
                key: key2,
                spec,
                reader: fast_reader,
                lut: dummy_lut(),
                quality: SpectrumQuality::Better,
                cutoff_hz: 0.0,
                calibrate: false,
                coarse_first: false,
            },
            &ctx,
        );
        if let Ok(mut state) = gate.0.lock() {
            state.1 = true;
            gate.1.notify_all();
        }

        let deadline = Instant::now() + Duration::from_secs(2);
        let mut seen_keys = Vec::new();
        while Instant::now() < deadline {
            if let Some(res) = worker.poll_latest() {
                seen_keys.push(res.key);
                if res.current && res.key == key2 {
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(seen_keys, vec![key2]);
        assert_eq!(repaints.load(Ordering::Relaxed), 1);
        assert!(!worker.busy());
    }

    #[test]
    fn invalidate_skips_stale_result_and_clears_busy() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let ctx = egui::Context::default();
        let repaints = Arc::new(AtomicUsize::new(0));
        let repaints_cb = Arc::clone(&repaints);
        ctx.set_request_repaint_callback(move |_info| {
            repaints_cb.fetch_add(1, Ordering::Relaxed);
        });
        let mut worker = SpectrumWorker::default();
        let key1 = dummy_key(16, 16, 48_000);
        let spec = SpectrumViewportSpec {
            width_px: 16,
            height_px: 16,
            start_ms: 0,
            end_ms: 1_000,
            sample_rate: 48_000,
            v_zoom: 1.0,
            freq_scale: SpectrumFreqScale::Linear,
        };
        let gate = start_blocked_job(&mut worker, &ctx, key1, spec, true);
        worker.invalidate();
        assert!(!worker.busy());
        if let Ok(mut state) = gate.0.lock() {
            state.1 = true;
            gate.1.notify_all();
        }
        std::thread::sleep(Duration::from_millis(40));
        assert!(worker.poll_latest().is_none());
        assert_eq!(repaints.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn poll_latest_always_observes_completed_repaint_and_invalidate_drains_queued_results() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let fast_reader: TilePcmReader = Arc::new(|_, count, out| {
            out.clear();
            out.resize(count, 0);
        });
        let spec = SpectrumViewportSpec {
            width_px: 16,
            height_px: 16,
            start_ms: 0,
            end_ms: 1_000,
            sample_rate: 48_000,
            v_zoom: 1.0,
            freq_scale: SpectrumFreqScale::Linear,
        };
        for iter in 0..20 {
            let ctx = egui::Context::default();
            let repaints = Arc::new(AtomicUsize::new(0));
            let repaints_cb = Arc::clone(&repaints);
            ctx.set_request_repaint_callback(move |_info| {
                // Brief yield inside repaint callback to expose any unlocked send-before-repaint race.
                std::thread::yield_now();
                repaints_cb.fetch_add(1, Ordering::SeqCst);
            });
            let mut worker = SpectrumWorker::default();
            let mut key = dummy_key(16, 16, 48_000);
            key.start_ms = i64::from(iter) * 100;
            worker.request(
                Job {
                    key,
                    spec,
                    reader: Arc::clone(&fast_reader),
                    lut: dummy_lut(),
                    quality: SpectrumQuality::Better,
                    cutoff_hz: 0.0,
                    calibrate: false,
                    coarse_first: false,
                },
                &ctx,
            );
            let deadline = Instant::now() + Duration::from_secs(2);
            let mut got = false;
            while Instant::now() < deadline {
                if let Some(res) = worker.poll_latest() {
                    assert_eq!(res.key, key);
                    assert_eq!(
                        repaints.load(Ordering::SeqCst),
                        1,
                        "repaint callback must have completed before poll_latest returns (iter {iter})"
                    );
                    got = true;
                    break;
                }
                std::thread::yield_now();
            }
            assert!(got, "worker must deliver result on iter {iter}");
        }

        // Queue a result without polling, wait until it arrives, then invalidate: poll_latest must be None.
        let ctx = egui::Context::default();
        let repaints = Arc::new(AtomicUsize::new(0));
        let repaints_cb = Arc::clone(&repaints);
        ctx.set_request_repaint_callback(move |_info| {
            repaints_cb.fetch_add(1, Ordering::SeqCst);
        });
        let mut worker = SpectrumWorker::default();
        let mut key_drop = dummy_key(16, 16, 48_000);
        key_drop.start_ms = 9_900;
        worker.request(
            Job {
                key: key_drop,
                spec,
                reader: fast_reader,
                lut: dummy_lut(),
                quality: SpectrumQuality::Better,
                cutoff_hz: 0.0,
                calibrate: false,
                coarse_first: false,
            },
            &ctx,
        );
        let deadline = Instant::now() + Duration::from_secs(2);
        while repaints.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        worker.invalidate();
        assert!(worker.poll_latest().is_none());
    }

    #[test]
    fn h09_12_recycle_pool_reuses_color_buffer_capacity_without_realloc() {
        let pool = Mutex::new(Vec::new());
        let buf = Vec::with_capacity(64);
        let orig_ptr = buf.as_ptr();
        push_recycled_color_buf(&pool, buf);
        let popped = pop_recycled_color_buf(&pool, 64);
        assert_eq!(popped.as_ptr(), orig_ptr);
        assert!(popped.capacity() >= 64);
        assert_eq!(popped.len(), 0);
    }

    #[test]
    #[allow(clippy::cast_possible_truncation)]
    fn opus_12_worker_switches_fft_resolution_across_quality_presets() {
        let ctx = egui::Context::default();
        let mut worker = SpectrumWorker::default();
        let lut = dummy_lut();
        let sr = 48_000_u32;
        let reader: TilePcmReader = Arc::new(move |start, count, out| {
            out.clear();
            out.extend((0..count).map(|i| {
                let t = (start + i) as f32 / sr as f32;
                ((std::f32::consts::TAU * 1_000.0 * t).sin() * 24_000.0) as i16
            }));
        });
        let spec = SpectrumViewportSpec {
            width_px: 32,
            height_px: 128,
            start_ms: 0,
            end_ms: 400,
            sample_rate: sr,
            v_zoom: 1.0,
            freq_scale: SpectrumFreqScale::Linear,
        };
        let mut key_low = dummy_key(32, 128, sr);
        key_low.end_ms = 400;
        key_low.spectrum_quality = SpectrumQuality::Regular.as_u8();
        worker.request(
            Job {
                key: key_low,
                spec,
                reader: Arc::clone(&reader),
                lut: lut.clone(),
                quality: SpectrumQuality::Regular,
                cutoff_hz: 4_000.0,
                calibrate: true,
                coarse_first: false,
            },
            &ctx,
        );
        let low_res = wait_result(&mut worker, key_low).expect("256-pt regular result");

        let mut key_ultra = key_low;
        key_ultra.spectrum_quality = SpectrumQuality::Insane.as_u8();
        worker.request(
            Job {
                key: key_ultra,
                spec,
                reader,
                lut,
                quality: SpectrumQuality::Insane,
                cutoff_hz: 4_000.0,
                calibrate: true,
                coarse_first: false,
            },
            &ctx,
        );
        let ultra_res = wait_result(&mut worker, key_ultra).expect("2048-pt insane result");

        assert_ne!(
            low_res.image.pixels, ultra_res.image.pixels,
            "Opus #12: 256-pt Regular vs 2048-pt Insane FFT quality must yield distinct spectrogram pixels"
        );
    }
}
