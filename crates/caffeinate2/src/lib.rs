//! The two command-line programs as a library for their bins and tests: the drop-in `caffeinate2`
//! (`dropin`) and the full CLI `caff` (`caff`). Not a library: no API stability. Use the `libcaff`
//! crate.

#[doc(hidden)]
pub mod caff;
#[doc(hidden)]
pub mod dropin;

use tracing_subscriber::filter::LevelFilter;

/// Sends `tracing` events at `level` and above to stderr and to the unified log (subsystem
/// `com.randomblock1.caffeinate2`, category `cli`). `level` is `--log-level`, else `RUST_LOG`
/// ([`env_level`]), else warnings. `caff` calls it once its arguments are parsed; the drop-in
/// does not, so that nothing but its proven start-up runs before its `fork`.
pub fn init_logging(level: Option<LevelFilter>) {
    use tracing_subscriber::layer::SubscriberExt as _;
    let level = level
        .or_else(|| {
            std::env::var("RUST_LOG")
                .ok()
                .as_deref()
                .and_then(env_level)
        })
        .unwrap_or(LevelFilter::WARN);
    let stderr = tracing_subscriber::fmt::layer()
        .with_writer(std::io::stderr)
        .without_time()
        .with_target(false);
    let subscriber = tracing_subscriber::registry()
        .with(level)
        .with(tracing_oslog::OsLogger::new(
            caffeinate2_sys::log::SUBSYSTEM,
            "cli",
        ))
        .with(stderr);
    // Only fails if a subscriber is already set.
    let _ = tracing_subscriber::util::SubscriberInitExt::try_init(subscriber);
}

/// The level a `RUST_LOG` value asks for. caff has no per-module filter, so each
/// comma-separated directive counts by its level alone (`debug`, `caffeinate2_ipc=trace`), and
/// the most verbose wins; `None` when no directive names a level.
#[must_use]
pub fn env_level(text: &str) -> Option<LevelFilter> {
    text.split(',')
        .filter_map(|d| level(d.rsplit('=').next()?.trim()))
        .max()
}

/// A level by name, in any case: `off`, `error`, `warn`, `info`, `debug` or `trace`. (tracing's
/// own `FromStr` also reads numbers and the empty string, which no one means.)
#[must_use]
pub fn level(name: &str) -> Option<LevelFilter> {
    Some(match name.to_ascii_lowercase().as_str() {
        "off" => LevelFilter::OFF,
        "error" => LevelFilter::ERROR,
        "warn" => LevelFilter::WARN,
        "info" => LevelFilter::INFO,
        "debug" => LevelFilter::DEBUG,
        "trace" => LevelFilter::TRACE,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use tracing_subscriber::filter::LevelFilter;

    use super::env_level;

    #[test]
    fn rust_log_levels() {
        assert_eq!(env_level("debug"), Some(LevelFilter::DEBUG));
        assert_eq!(env_level("INFO"), Some(LevelFilter::INFO));
        assert_eq!(env_level("off"), Some(LevelFilter::OFF));
        assert_eq!(
            env_level("warn,caffeinate2_ipc=trace"),
            Some(LevelFilter::TRACE)
        );
        assert_eq!(env_level(" error , x=info "), Some(LevelFilter::INFO));
        assert_eq!(env_level(""), None);
        assert_eq!(env_level("caffeinate2_ipc"), None);
        assert_eq!(env_level("loud"), None);
        assert_eq!(env_level("1"), None);
    }
}
