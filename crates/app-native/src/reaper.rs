//! Non-blocking background reaper (`hlouis-media-reaper`) for heavy media teardown and thread
//! joins so dropping `NativeAudio`, `NativeVideo`, or `VideoPlayerHandle` never stalls the UI
//! thread, plus clean shutdown draining before `ExitProcess`.

#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

type ReaperTask = Box<dyn FnOnce() + Send + 'static>;

struct ReaperWorker {
    tx: Sender<ReaperTask>,
    join: JoinHandle<()>,
    done: Arc<(Mutex<bool>, Condvar)>,
}

struct ReaperQueue {
    worker: Mutex<Option<ReaperWorker>>,
    closed: AtomicBool,
}

impl ReaperQueue {
    const fn new() -> Self {
        Self {
            worker: Mutex::new(None),
            closed: AtomicBool::new(false),
        }
    }

    fn send_or_run(&self, task: ReaperTask) {
        if self.closed.load(Ordering::Acquire) {
            task();
            return;
        }
        let sender = {
            let mut guard = self.worker.lock().unwrap_or_else(PoisonError::into_inner);
            if self.closed.load(Ordering::Acquire) {
                None
            } else {
                if guard.is_none() {
                    *guard = spawn_reaper_worker();
                }
                guard.as_ref().map(|w| w.tx.clone())
            }
        };
        match sender {
            Some(tx) => {
                if let Err(err) = tx.send(task) {
                    (err.0)();
                }
            }
            None => task(),
        }
    }

    fn shutdown_and_drain(&self, timeout: Duration) -> bool {
        self.closed.store(true, Ordering::Release);
        let worker = self
            .worker
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        let Some(ReaperWorker { tx, join, done }) = worker else {
            return true;
        };
        drop(tx);
        let (done_mu, done_cv) = &*done;
        let deadline = Instant::now().checked_add(timeout);
        let mut finished = done_mu.lock().unwrap_or_else(PoisonError::into_inner);
        while !*finished {
            let Some(rem) = deadline.map(|d| d.saturating_duration_since(Instant::now())) else {
                let (next, _) = done_cv
                    .wait_timeout(finished, timeout)
                    .unwrap_or_else(PoisonError::into_inner);
                finished = next;
                break;
            };
            if rem.is_zero() {
                return false;
            }
            let (next, wait_res) = done_cv
                .wait_timeout(finished, rem)
                .unwrap_or_else(PoisonError::into_inner);
            finished = next;
            if wait_res.timed_out() && !*finished {
                return false;
            }
        }
        drop(finished);
        let _ = join.join();
        true
    }
}

fn spawn_reaper_worker() -> Option<ReaperWorker> {
    let (tx, rx) = mpsc::channel::<ReaperTask>();
    let done = Arc::new((Mutex::new(false), Condvar::new()));
    let worker_done = Arc::clone(&done);
    let join = std::thread::Builder::new()
        .name("hlouis-media-reaper".to_owned())
        .spawn(move || {
            while let Ok(task) = rx.recv() {
                task();
            }
            let (done_mu, done_cv) = &*worker_done;
            *done_mu.lock().unwrap_or_else(PoisonError::into_inner) = true;
            done_cv.notify_all();
        })
        .ok()?;
    Some(ReaperWorker { tx, join, done })
}

fn global_reaper() -> &'static ReaperQueue {
    static REAPER: OnceLock<ReaperQueue> = OnceLock::new();
    REAPER.get_or_init(ReaperQueue::new)
}

/// Enqueues `value` to be dropped on the background `hlouis-media-reaper` worker thread.
pub(crate) fn retire<T: Send + 'static>(value: T) {
    global_reaper().send_or_run(Box::new(move || drop(value)));
}

/// Enqueues `handle.join()` on the background `hlouis-media-reaper` worker thread.
pub(crate) fn retire_join(handle: JoinHandle<()>) {
    global_reaper().send_or_run(Box::new(move || {
        let _ = handle.join();
    }));
}

/// Closes the reaper queue and waits up to `timeout` for pending COM/DX12/D3D11/FFmpeg drops
/// to finish before process teardown.
#[must_use]
pub fn shutdown_and_drain(timeout: Duration) -> bool {
    global_reaper().shutdown_and_drain(timeout)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn h14_09_shutdown_and_drain_waits_for_queued_drops_and_respects_reentrant_retire() {
        let queue = Arc::new(ReaperQueue::new());
        let completed = Arc::new(AtomicUsize::new(0));

        #[allow(clippy::items_after_statements)]
        struct DropCounter {
            queue: Arc<ReaperQueue>,
            completed: Arc<AtomicUsize>,
            recurse: bool,
        }
        #[allow(clippy::items_after_statements)]
        impl Drop for DropCounter {
            fn drop(&mut self) {
                std::thread::sleep(Duration::from_millis(20));
                if self.recurse {
                    let c = Arc::clone(&self.completed);
                    self.queue.send_or_run(Box::new(move || {
                        c.fetch_add(1, Ordering::AcqRel);
                    }));
                }
                self.completed.fetch_add(1, Ordering::AcqRel);
            }
        }

        queue.send_or_run(Box::new({
            let q = Arc::clone(&queue);
            let c = Arc::clone(&completed);
            move || {
                drop(DropCounter {
                    queue: q,
                    completed: c,
                    recurse: true,
                });
            }
        }));

        assert!(queue.shutdown_and_drain(Duration::from_secs(2)));
        assert_eq!(completed.load(Ordering::Acquire), 2);
        // Post-shutdown tasks execute inline without hanging or respawning.
        queue.send_or_run(Box::new({
            let c = Arc::clone(&completed);
            move || {
                c.fetch_add(1, Ordering::AcqRel);
            }
        }));
        assert_eq!(completed.load(Ordering::Acquire), 3);
    }

    #[test]
    fn h14_09_shutdown_and_drain_times_out_if_worker_stalled() {
        let queue = ReaperQueue::new();
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        queue.send_or_run(Box::new(move || {
            let _ = rx.recv_timeout(Duration::from_secs(2));
        }));
        assert!(!queue.shutdown_and_drain(Duration::from_millis(15)));
        let _ = tx.send(());
    }
}
