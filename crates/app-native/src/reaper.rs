//! Non-blocking background reaper (`hlouis-media-reaper`) for heavy media teardown and thread
//! joins so dropping `NativeAudio`, `NativeVideo`, or `VideoPlayerHandle` never stalls the UI
//! thread.

use std::sync::OnceLock;
use std::sync::mpsc::{self, Sender};
use std::thread::JoinHandle;

type ReaperTask = Box<dyn FnOnce() + Send + 'static>;

fn reaper_sender() -> &'static Sender<ReaperTask> {
    static REAPER_TX: OnceLock<Sender<ReaperTask>> = OnceLock::new();
    REAPER_TX.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<ReaperTask>();
        let _ = std::thread::Builder::new()
            .name("hlouis-media-reaper".to_owned())
            .spawn(move || {
                while let Ok(task) = rx.recv() {
                    task();
                }
            });
        tx
    })
}

/// Enqueues `value` to be dropped on the background `hlouis-media-reaper` worker thread.
pub(crate) fn retire<T: Send + 'static>(value: T) {
    let task: ReaperTask = Box::new(move || drop(value));
    if let Err(err) = reaper_sender().send(task) {
        (err.0)();
    }
}

/// Enqueues `handle.join()` on the background `hlouis-media-reaper` worker thread.
pub(crate) fn retire_join(handle: JoinHandle<()>) {
    let task: ReaperTask = Box::new(move || {
        let _ = handle.join();
    });
    if let Err(err) = reaper_sender().send(task) {
        (err.0)();
    }
}
