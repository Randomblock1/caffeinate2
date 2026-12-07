//! `caffeinate2-tray`: the menu bar app. The panic hook, the macOS 15 check, `--version` and
//! `--help`, then `caffeinate2_tray`. Keeps the default link so AppKit classes found only at
//! runtime still load.
//!
//! The run-time `Selection` picks the paths and login item: PROD in release builds; DEV under `$D`
//! in debug builds, or in `--instance-dir`'s or `CAFF_INSTANCE_DIR`'s directory, which refuses to run beside any other tray, skips the
//! 0.9 migration and hides Start at Login.

use std::ffi::OsString;
use std::path::Path;
use std::process::ExitCode;

use caffeinate2_core::login_item::LoginItem;
use caffeinate2_core::settings;
use caffeinate2_sys::paths::{self, Selection};
use caffeinate2_sys::{log, sysctl, user};
use caffeinate2_tray::appkit::app::{self, Setup};
use caffeinate2_tray::appkit::service;
use caffeinate2_tray::logging;
use caffeinate2_tray::shell::{self, Args, Login};
use objc2::MainThreadMarker;

fn main() -> ExitCode {
    caffeinate2_sys::process::abort_on_panic_to(c"tray");
    logging::init();
    if !shell::macos_supported(sysctl::macos_major()) {
        log::write_stderr(shell::NEEDS_MACOS_15.as_bytes());
        return ExitCode::from(1);
    }
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let instance_dir = match shell::parse_args(&args) {
        Args::Run(dir) => dir,
        Args::Version => return print(&shell::version_line()),
        Args::Help => return print(shell::HELP),
        Args::Bad => {
            log::write_stderr(shell::USAGE.as_bytes());
            return ExitCode::from(2);
        }
    };
    // `getpwuid_r`, never `$HOME`.
    let Some(home) = user::home_dir() else {
        log::write_stderr(b"caffeinate2-tray: this user has no home directory\n");
        return ExitCode::from(1);
    };
    let selection = Selection::with_dir(instance_dir, user::uid());
    if let Selection::Dev(dir) = &selection
        && let Err(e) = paths::prepare_dev_dir(dir)
    {
        log::write_stderr(format!("caffeinate2-tray: {}: {e}\n", dir.display()).as_bytes());
        return ExitCode::from(1);
    }
    let setup = setup(&selection, &home);
    let _lock = match shell::single_instance(&setup.user.tray_lock) {
        Ok(Some(lock)) => lock,
        Ok(None) => {
            log::write_stderr(shell::ALREADY_RUNNING.as_bytes());
            return ExitCode::SUCCESS;
        }
        Err(e) => {
            let path = setup.user.tray_lock.display();
            log::write_stderr(format!("caffeinate2-tray: {path}: {e}\n").as_bytes());
            return ExitCode::from(1);
        }
    };
    if selection.is_prod() {
        shell::migrate(
            &setup.user.config,
            &setup.user.legacy_config,
            &home,
            &setup.login,
            &mut |level, message| logging::log(level, &message),
        );
    } else {
        // After the lock, so a second copy of this build reports "already running"; the guard
        // then catches any other tray, whose lock is elsewhere.
        let own = i32::try_from(std::process::id()).unwrap_or(-1);
        let trays = caffeinate2_sys::system::tray_processes();
        if let Some(pid) = shell::other_tray(own, &trays) {
            log::write_stderr(shell::other_tray_message(pid).as_bytes());
            return ExitCode::from(1);
        }
    }
    app::run(setup)
}

fn print(text: &str) -> ExitCode {
    match log::write_stdout(text.as_bytes()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::from(1),
    }
}

/// The paths and login item of `selection`. DEV's login item is never told to launchd, and DEV
/// hides Start at Login. PROD inside `caffeinate2.app` registers the app itself
/// (`SMAppService.mainApp`); a bare binary writes the launch agent.
fn setup(selection: &Selection, home: &Path) -> Setup {
    let app = MainThreadMarker::new()
        .filter(|_| selection.is_prod())
        .and_then(service::main_app);
    Setup {
        instance: selection.instance(),
        user: {
            let mut user = selection.user_paths(home);
            user.config = settings::config_path(&user.config);
            user
        },
        login: Login {
            agent: LoginItem::of(selection, home, user::uid()),
            app,
        },
        home: Some(home.to_owned()),
        show_login_item: selection.is_prod(),
    }
}
