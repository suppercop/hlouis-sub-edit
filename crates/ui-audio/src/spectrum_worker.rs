use super::{
    ColorImage, ColorLut, RealtimeSpectrumRenderer, SpectrumViewportSpec, TextureCacheKey,
    TilePcmReader,
};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};

pub(super) struct Job {
    pub key: TextureCacheKey,
    pub spec: SpectrumViewportSpec,
    pub reader: TilePcmReader,
    pub lut: ColorLut,
    pub calibrate: bool,
}

pub(super) struct SpectrumResult {
    pub image: ColorImage,
    pub current: bool,
}

struct Connection {
    tx: Sender<(u64, Job)>,
    rx: Receiver<(u64, TextureCacheKey, ColorImage)>,
}

/// One in-flight viewport is enough. Intermediate decode updates and scroll positions coalesce.
#[derive(Default)]
pub(super) struct SpectrumWorker {
    connection: Option<Connection>,
    pending: bool,
    revision: u64,
    displayed: Option<TextureCacheKey>,
    failed: bool,
}

impl SpectrumWorker {
    pub fn invalidate(&mut self) {
        self.revision = self.revision.wrapping_add(1);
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

    pub fn busy(&self) -> bool {
        self.pending
    }

    pub fn poll(&mut self, key: TextureCacheKey) -> Option<SpectrumResult> {
        match self.connection.as_ref()?.rx.try_recv() {
            Ok((revision, rendered_key, image)) => {
                self.pending = false;
                if key != rendered_key {
                    return None;
                }
                self.displayed = Some(key);
                Some(SpectrumResult {
                    image,
                    current: revision == self.revision,
                })
            }
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => {
                self.pending = false;
                self.connection = None;
                None
            }
        }
    }

    pub fn request(&mut self, job: Job, ctx: &egui::Context) {
        if self.connection.is_none() {
            let (tx, jobs) = mpsc::channel();
            let (results, rx) = mpsc::channel();
            let worker_ctx = ctx.clone();
            if std::thread::Builder::new()
                .name("hlouis-spectrum-viewport".into())
                .spawn(move || run(&jobs, &results, &worker_ctx))
                .is_err()
            {
                self.failed = true;
                ctx.request_repaint();
                return;
            }
            self.connection = Some(Connection { tx, rx });
        }
        self.pending = self
            .connection
            .as_ref()
            .is_some_and(|connection| connection.tx.send((self.revision, job)).is_ok());
        if !self.pending {
            self.connection = None;
            ctx.request_repaint();
        }
    }
}

fn run(
    jobs: &Receiver<(u64, Job)>,
    results: &Sender<(u64, TextureCacheKey, ColorImage)>,
    ctx: &egui::Context,
) {
    let mut renderer = RealtimeSpectrumRenderer::new(512);
    let mut pixels = Vec::new();
    let mut pcm = Vec::new();
    while let Ok((revision, job)) = jobs.recv() {
        let _trace = perf_metrics::frame_trace::span("worker.spectrum_fft");
        let spec = job.spec;
        pixels.resize(spec.width_px * spec.height_px, job.lut.normal[0]);
        renderer.reset_calibration();
        pcm.clear();
        let mut pcm_start = 0;
        let columns = if job.calibrate { spec.width_px } else { 32 };
        for start in (0..spec.width_px).step_by(columns) {
            renderer.render_columns_range_with(
                spec,
                start..(start + columns).min(spec.width_px),
                &job.lut,
                |sample, count, out| {
                    // Reuse overlapping FFT windows inside a job. A fresh job rereads PCM
                    // so an Exact block can replace a previous Provisional or empty block.
                    if sample < pcm_start || sample.saturating_add(count) > pcm_start + pcm.len() {
                        pcm_start = sample;
                        (job.reader)(sample, count.max(8_192), &mut pcm);
                    }
                    let offset = sample - pcm_start;
                    let end = offset.saturating_add(count).min(pcm.len());
                    out.clear();
                    out.extend_from_slice(&pcm[offset..end]);
                },
                &mut pixels,
            );
        }
        let image = ColorImage::new(
            [spec.width_px, spec.height_px],
            pixels
                .iter()
                .map(|c| egui::Color32::from_rgb(c.r, c.g, c.b))
                .collect(),
        );
        if results.send((revision, job.key, image)).is_err() {
            return;
        }
        ctx.request_repaint();
    }
}
