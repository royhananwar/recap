//! `--verbose` pipeline tracing.
//!
//! Off by default. When enabled (by `commands::run` from the global `--verbose`
//! flag) helpers print short `area: message` lines to stderr describing what is
//! happening while a report is generated (collector reads, `glab`/`git` calls,
//! DB reads/writes, inference, sessionization). stdout is never touched.
//!
//! Trace lines must never include prompt contents, file contents, tokens or
//! secrets — only counts, paths, endpoints and timings.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

static VERBOSE: AtomicBool = AtomicBool::new(false);

pub fn set_verbose(on: bool) {
    VERBOSE.store(on, Ordering::Relaxed);
}

pub fn is_verbose() -> bool {
    VERBOSE.load(Ordering::Relaxed)
}

/// Print one `{area}: {msg}` trace line to stderr when verbose is on.
pub fn trace(area: &str, msg: impl AsRef<str>) {
    if is_verbose() {
        eprintln!("{area}: {}", msg.as_ref());
    }
}

/// Print one `{area}: {msg} ({seconds:.2}s)` trace line to stderr when verbose is on.
pub fn trace_timed(area: &str, msg: impl AsRef<str>, elapsed: Duration) {
    if is_verbose() {
        eprintln!("{area}: {} ({:.2}s)", msg.as_ref(), elapsed.as_secs_f64());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verbose_flag_toggles() {
        // The flag is process-global, so restore the previous value.
        let before = is_verbose();
        set_verbose(true);
        assert!(is_verbose());
        set_verbose(false);
        assert!(!is_verbose());
        set_verbose(before);
    }
}
