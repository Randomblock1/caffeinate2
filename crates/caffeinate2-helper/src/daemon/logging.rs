//! The daemon's log lines go to the unified log (subsystem `com.randomblock1.caffeinate2`,
//! category `helper`, through the bin's subscriber) at the level `step` gives each one; nothing
//! is inferred from a line's text.

use caffeinate2_sys::system::Level;

/// Logs one line at its level.
pub(super) fn emit(level: Level, line: &str) {
    match level {
        Level::Info => tracing::info!("{line}"),
        Level::Error => tracing::error!("{line}"),
    }
}
