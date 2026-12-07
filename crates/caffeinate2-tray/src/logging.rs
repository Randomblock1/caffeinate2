//! The tray's log: `tracing` events to the unified log, subsystem
//! `com.randomblock1.caffeinate2`, category `tray`.

use crate::core::Level;
use caffeinate2_sys::log as raw;

/// Sends `tracing` events to the unified log. The bin calls it once, right after the panic hook.
pub fn init() {
    use tracing_subscriber::layer::SubscriberExt as _;
    let subscriber =
        tracing_subscriber::registry().with(tracing_oslog::OsLogger::new(raw::SUBSYSTEM, "tray"));
    // Only fails if a subscriber is already set.
    let _ = tracing::subscriber::set_global_default(subscriber);
}

/// Logs `message` at `level`.
pub fn log(level: Level, message: &str) {
    match level {
        Level::Info => tracing::info!("{message}"),
        Level::Warn => tracing::warn!("{message}"),
        Level::Error => tracing::error!("{message}"),
    }
}
