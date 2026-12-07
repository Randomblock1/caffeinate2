//! `caffeinate2-helper`: the root daemon, started only by launchd. A short main: the panic hook,
//! the run-time instance (PROD in release builds, DEV in debug builds or under `--instance-dir`
//! or `CAFF_INSTANCE_DIR`), the unified log, then `caffeinate2_helper::daemon::main`,
//! `install::run` or `--version`.

use std::ffi::OsString;
use std::process::ExitCode;

use caffeinate2_helper::daemon;
use caffeinate2_helper::install::{self, Verb};
use caffeinate2_ipc::proto;
use caffeinate2_sys::paths::{self, Selection};
use caffeinate2_sys::{log, user};

const USAGE: &str =
    "usage: caffeinate2-helper [--instance-dir DIR] [install | uninstall | --version]\n";

fn main() -> ExitCode {
    // The hook writes to the unified log itself, so even a panic before `init_logging` reaches
    // it rather than launchd's /dev/null.
    caffeinate2_sys::process::abort_on_panic_to(c"helper");
    init_logging();
    let mut args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let Ok(dir) = paths::take_instance_dir(&mut args) else {
        log::write_stderr(USAGE.as_bytes());
        return ExitCode::from(64);
    };
    // launchd starts PROD with neither `--instance-dir` nor `CAFF_INSTANCE_DIR`; a DEV instance
    // run as root, or PROD run other than as root, is refused by the daemon's euid check.
    let selection = Selection::with_dir(dir, user::uid());
    let inst = selection.instance();
    let code = match args.as_slice() {
        [] => match &selection {
            Selection::Dev(dir) => match paths::prepare_dev_dir(dir) {
                Ok(()) => daemon::main(&inst),
                Err(e) => {
                    let line = format!("caffeinate2-helper: {}: {e}\n", dir.display());
                    log::write_stderr(line.as_bytes());
                    1
                }
            },
            Selection::Prod => daemon::main(&inst),
        },
        // DEV exits 64 and installs nothing.
        [verb] if verb == "install" => install::run(&inst, Verb::Install),
        [verb] if verb == "uninstall" => install::run(&inst, Verb::Uninstall),
        [flag] if flag == "--version" => {
            let line = format!(
                "caffeinate2-helper {} protocol={} instance={} build={}\n",
                env!("CARGO_PKG_VERSION"),
                proto::PROTO,
                inst.name(),
                proto::BUILD_ID,
            );
            u8::from(log::write_stdout(line.as_bytes()).is_err())
        }
        _ => {
            log::write_stderr(USAGE.as_bytes());
            64
        }
    };
    ExitCode::from(code)
}

/// Sends `tracing` events to the unified log, category `helper`.
fn init_logging() {
    use tracing_subscriber::layer::SubscriberExt as _;
    let subscriber =
        tracing_subscriber::registry().with(tracing_oslog::OsLogger::new(log::SUBSYSTEM, "helper"));
    // Only fails if a subscriber is already set, and this runs once, first.
    let _ = tracing::subscriber::set_global_default(subscriber);
}
