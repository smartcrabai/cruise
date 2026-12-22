//! Lifecycle lines of `daemon.log`. Each names its time and the process that wrote it, so
//! that a daemon which ended without one stands out.
use std::io::Write as _;
use std::path::Path;

pub(crate) fn line(message: &str) -> String {
    format!(
        "{} [PID {}] cruise daemon {message}",
        crate::session::current_iso8601(),
        std::process::id()
    )
}

/// Record what happened to a daemon that cannot log it itself. Best effort: without a log,
/// there was no detached daemon.
pub(crate) fn append(path: &Path, message: &str) {
    if let Ok(mut file) = std::fs::OpenOptions::new().append(true).open(path) {
        let _ = writeln!(file, "{}", line(message));
    }
}

pub(crate) fn abandoned(record: &super::instance::InstanceRecord) -> String {
    format!(
        "PID {} (version {}, started {}) ended without completing its shutdown; it was killed or crashed",
        record.pid,
        record.version,
        crate::session::iso8601_from_unix(record.started_at)
    )
}

/// Precede every panic message with a stamped line; the default message has no time.
pub(crate) fn stamp_panics() {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        eprintln!("{}", line("panicked"));
        default(info);
    }));
}
