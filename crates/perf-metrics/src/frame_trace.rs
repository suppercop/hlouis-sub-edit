//! Opt-in CPU-side playback trace shared by the editor and its media workers.

use std::ffi::OsStr;
use std::io::{self, Write};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::Instant;

struct Trace {
    origin: Instant,
    events: Mutex<Vec<Event>>,
}

struct Event {
    name: &'static str,
    start: Instant,
    end: Instant,
}

static TRACE: OnceLock<Option<Trace>> = OnceLock::new();

fn env_enables_trace(value: Option<&OsStr>) -> bool {
    value.is_some_and(|v| !v.is_empty())
}

fn trace() -> Option<&'static Trace> {
    TRACE
        .get_or_init(|| {
            let val = std::env::var_os("HLOUIS_FRAME_TRACE");
            env_enables_trace(val.as_deref()).then(|| Trace {
                origin: Instant::now(),
                events: Mutex::new(Vec::with_capacity(131_072)),
            })
        })
        .as_ref()
}

/// Starts a span when `HLOUIS_FRAME_TRACE` is set to a non-empty value.
#[must_use]
pub fn span(name: &'static str) -> Span {
    Span(trace().map(|trace| (trace, name, Instant::now())))
}

/// One timed operation, recorded on drop.
pub struct Span(Option<(&'static Trace, &'static str, Instant)>);

impl Drop for Span {
    fn drop(&mut self) {
        if let Some((trace, name, start)) = self.0 {
            let end = Instant::now();
            let mut events = trace.events.lock().unwrap_or_else(PoisonError::into_inner);
            if events.len() < events.capacity() {
                events.push(Event { name, start, end });
            }
        }
    }
}

/// Writes recorded spans with start and end times in microseconds from a common origin.
pub fn write(mut output: impl Write) -> io::Result<()> {
    if let Some(trace) = trace() {
        let events = trace.events.lock().unwrap_or_else(PoisonError::into_inner);
        writeln!(output, "span,start_us,end_us")?;
        for event in &*events {
            writeln!(
                output,
                "{},{},{}",
                event.name,
                event.start.duration_since(trace.origin).as_micros(),
                event.end.duration_since(trace.origin).as_micros()
            )?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_env_var_does_not_enable_trace() {
        assert!(!env_enables_trace(None));
        assert!(!env_enables_trace(Some(OsStr::new(""))));
        assert!(env_enables_trace(Some(OsStr::new("1"))));
        assert!(env_enables_trace(Some(OsStr::new("/tmp/trace.csv"))));
    }
}
