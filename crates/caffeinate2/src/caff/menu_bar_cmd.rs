//! `caff menu-bar start | stop | restart | status | enable | disable`. `start` goes through
//! launchd when the login item is loaded (so launchd still restarts a crashed tray), else opens
//! caffeinate2.app when it registered itself, else runs the `caffeinate2-tray` next to caff,
//! detached. `stop` is SIGTERM, which the tray takes as its Quit row; the clean exit keeps
//! launchd's `KeepAlive = { SuccessfulExit = false }` from starting it again. `enable` and
//! `disable` are the launch agent over the shared `caffeinate2_core::login_item`; `status` also
//! reports caffeinate2.app's own login item, from the record the app keeps
//! (`login_item::AppRecord`).

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use super::cli::MenuBarAction;

use caffeinate2_core::context::Context;
use caffeinate2_core::login_item::{self, AppRecord, LoginItemError, State};
use caffeinate2_core::sessions;
use caffeinate2_sys::install::{Env, Output, run};
use caffeinate2_sys::paths::{INSTANCE_DIR_FLAG, InstanceKind};
use caffeinate2_sys::spawn::{self, Child, SpawnBuilder};
use caffeinate2_sys::{clock, log, system};

/// Where Homebrew's cask and a drag-install put the app.
const APP: &str = "caffeinate2.app";
const BREW_CASK: &str = "brew install --cask randomblock1/tap/caffeinate2-app";
/// How long `start` waits for the tray to take its lock, and `stop` for it to exit.
const WAIT: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_millis(50);

/// `caff menu-bar`.
#[must_use]
pub fn main(action: MenuBarAction, ctx: &Context, quiet: bool) -> ExitCode {
    match action {
        MenuBarAction::Start => match running(ctx) {
            Some(pid) => say(
                quiet,
                &format!("Menu bar app is already running (pid {pid}).\n"),
            ),
            None => match start(ctx) {
                Ok(pid) => say(quiet, &format!("Menu bar app started (pid {pid}).\n")),
                Err(line) => fail(&line),
            },
        },
        MenuBarAction::Stop => match stop(ctx) {
            Ok(Some(_)) => say(quiet, "Menu bar app quit.\n"),
            Ok(None) => say(quiet, "Menu bar app is not running.\n"),
            Err(line) => fail(&line),
        },
        MenuBarAction::Restart => {
            match stop(ctx).and_then(|was| start(ctx).map(|pid| (was, pid))) {
                Ok((Some(_), pid)) => say(quiet, &format!("Menu bar app restarted (pid {pid}).\n")),
                Ok((None, pid)) => say(quiet, &format!("Menu bar app started (pid {pid}).\n")),
                Err(line) => fail(&line),
            }
        }
        MenuBarAction::Status => {
            let app = login_item::read_app_record(&ctx.user.login_app);
            let text = status_text(
                running(ctx),
                &login_item::state(&ctx.login_item),
                app.as_ref(),
            );
            // A closed stdout changes nothing.
            let _ = log::write_stdout(text.as_bytes());
            ExitCode::SUCCESS
        }
        MenuBarAction::Enable | MenuBarAction::Disable => login(action, ctx, quiet),
    }
}

/// `enable` and `disable`: the launch agent.
fn login(action: MenuBarAction, ctx: &Context, quiet: bool) -> ExitCode {
    let item = &ctx.login_item;
    let enable = matches!(action, MenuBarAction::Enable);
    let result = if enable {
        login_item::tray_program().and_then(|tray| login_item::on(item, &tray))
    } else {
        login_item::off(item)
    };
    match result {
        Ok(()) if enable => say(quiet, "Menu bar app will start at login.\n"),
        Ok(()) => say(quiet, "Menu bar app will not start at login.\n"),
        Err(LoginItemError::TrayMissing(path)) => fail(&missing_tray_line(
            &path,
            homebrew(),
            installed_app(ctx).as_deref(),
        )),
        Err(e) => fail(&error_line(&e)),
    }
}

/// The pid of this instance's running menu bar app.
fn running(ctx: &Context) -> Option<i32> {
    system::tray_process(&ctx.user.tray_lock)
}

/// Starts the menu bar app and waits for it to take its lock; its pid, or the line to print.
fn start(ctx: &Context) -> Result<i32, String> {
    let child = launch(ctx)?;
    let deadline = clock::monotonic() + WAIT;
    loop {
        if let Some(pid) = running(ctx) {
            return Ok(pid);
        }
        if let Some(pid) = child
            && let Ok(Some(Child::Exited(code) | Child::Signaled(code))) = spawn::wait_child(pid)
        {
            return Err(format!(
                "caff: the menu bar app exited as it started (status {code}).\n"
            ));
        }
        if clock::monotonic() >= deadline {
            return Err(format!(
                "caff: the menu bar app did not start within {} s.\n",
                WAIT.as_secs()
            ));
        }
        std::thread::sleep(POLL);
    }
}

/// Asks launchd, the app or the tray next to caff to start; the pid of a tray caff spawned
/// itself, to notice it exiting at once.
fn launch(ctx: &Context) -> Result<Option<i32>, String> {
    match login_item::kickstart(&ctx.login_item) {
        Ok(true) => return Ok(None),
        Ok(false) => {}
        Err(e) => return Err(error_line(&e)),
    }
    let dev = match &ctx.instance.kind {
        InstanceKind::Dev { fakes } => Some(fakes.parent().unwrap_or(fakes).to_path_buf()),
        InstanceKind::Prod { .. } => None,
    };
    if dev.is_none()
        && let Some(app) = login_item::read_app_record(&ctx.user.login_app)
        && app.registered
    {
        return open(&app.app).map(|()| None);
    }
    match login_item::tray_program() {
        Ok(tray) => spawn_tray(&tray, dev.as_deref()).map(Some),
        Err(LoginItemError::TrayMissing(path)) => match installed_app(ctx) {
            Some(app) if dev.is_none() => open(&app).map(|()| None),
            _ if homebrew() => Err(format!(
                "caff: Homebrew's caffeinate2 has no menu bar app. Install it with: {BREW_CASK}\n"
            )),
            _ => Err(e170(&path)),
        },
        Err(e) => Err(error_line(&e)),
    }
}

/// The tray, detached into its own session with its stdio on `/dev/null`; a DEV instance's
/// directory goes with it.
fn spawn_tray(tray: &Path, dev: Option<&Path>) -> Result<i32, String> {
    let mut argv = vec![tray.as_os_str()];
    if let Some(dir) = dev {
        argv.extend([OsStr::new(INSTANCE_DIR_FLAG), dir.as_os_str()]);
    }
    SpawnBuilder::new(argv)
        .setsid(true)
        .dev_null(0)
        .dev_null(1)
        .dev_null(2)
        .spawn()
        .map_err(|e| format!("caff: cannot start {}: {e}\n", tray.display()))
}

/// `open <app>`.
fn open(app: &Path) -> Result<(), String> {
    let argv = [OsStr::new("/usr/bin/open"), app.as_os_str()];
    match run(&argv, Env::Inherit, Output::Null, Output::Capture) {
        Ok(done) if done.status == 0 => Ok(()),
        Ok(done) => Err(format!(
            "caff: cannot open {}: {}\n",
            app.display(),
            String::from_utf8_lossy(&done.output).trim()
        )),
        Err(e) => Err(format!("caff: cannot open {}: {e}\n", app.display())),
    }
}

/// Quits the running menu bar app: its pid when there was one, or the line to print.
fn stop(ctx: &Context) -> Result<Option<i32>, String> {
    let Some(pid) = running(ctx) else {
        return Ok(None);
    };
    sessions::terminate(pid, WAIT, || running(ctx) == Some(pid))
        .map(|()| Some(pid))
        .map_err(|e| format!("caff: cannot quit the menu bar app (pid {pid}): {e}\n"))
}

fn say(quiet: bool, line: &str) -> ExitCode {
    if !quiet {
        let _ = log::write_stdout(line.as_bytes());
    }
    ExitCode::SUCCESS
}

fn fail(line: &str) -> ExitCode {
    log::write_stderr(line.as_bytes());
    ExitCode::from(1)
}

/// `status`'s output: whether the app runs, then its login item.
fn status_text(running: Option<i32>, state: &State, app: Option<&AppRecord>) -> String {
    let run = match running {
        Some(pid) => format!("yes (pid {pid})"),
        None => "no".to_owned(),
    };
    format!(
        "Running: {run}\nStart at Login: {}",
        status_line(state, app)
    )
}

/// The login item: the launch agent's state, or the app's registration when the app has one (a
/// broken launch agent is still said first: it is what needs fixing).
fn status_line(state: &State, app: Option<&AppRecord>) -> String {
    match (state, app) {
        (State::Broken { program }, _) => format!("broken: {} is missing\n", program.display()),
        (_, Some(app)) if app.starts() => format!("on, {}\n", app.by()),
        (_, Some(app)) if app.registered => format!(
            "off, {} but not allowed in System Settings > General > Login Items & Extensions\n",
            app.by()
        ),
        (State::On, _) => "on\n".to_owned(),
        (State::Off, _) => "off\n".to_owned(),
    }
}

/// "cannot find caffeinate2-tray" for a missing tray; `caff: {error}` for the rest.
fn error_line(e: &LoginItemError) -> String {
    match e {
        LoginItemError::TrayMissing(path) => e170(path),
        e => format!("caff: {e}\n"),
    }
}

/// `enable` without a `caffeinate2-tray` beside caff: point at the app's own Start at Login when the
/// app is installed, or at its cask when this caff came from Homebrew (whose formula has no
/// menu bar app), else E170.
fn missing_tray_line(tray: &Path, homebrew: bool, app: Option<&Path>) -> String {
    match app {
        Some(app) => format!(
            "caff: {} is installed: turn on Start at Login in its menu, which registers the app \
             itself (a LaunchAgent would start it a second time).\n",
            app.display()
        ),
        None if homebrew => format!(
            "caff: Homebrew's caffeinate2 has no menu bar app. Install it with: {BREW_CASK}\n\
             then turn on Start at Login in its menu.\n"
        ),
        None => e170(tray),
    }
}

/// This caff runs from Homebrew's Cellar.
fn homebrew() -> bool {
    std::env::current_exe()
        .and_then(std::fs::canonicalize)
        .is_ok_and(|exe| exe.to_string_lossy().contains("/Cellar/"))
}

/// caffeinate2.app in `/Applications` or `~/Applications`.
fn installed_app(ctx: &Context) -> Option<PathBuf> {
    let system = Path::new("/Applications").join(APP);
    let user = ctx.home.as_ref().map(|h| h.join("Applications").join(APP));
    std::iter::once(system).chain(user).find(|p| p.is_dir())
}

fn e170(path: &Path) -> String {
    format!(
        "caff: cannot find caffeinate2-tray next to caff ({}).\n",
        path.display()
    )
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::path::PathBuf;

    use super::{error_line, missing_tray_line, status_line, status_text};
    use caffeinate2_core::login_item::{AppRecord, LoginItemError, State};

    // `status`: `on`, `off`, or `broken: {path} is missing`, exit 0.
    #[test]
    fn sec2_8_status_lines() {
        assert_eq!(status_line(&State::On, None), "on\n");
        assert_eq!(status_line(&State::Off, None), "off\n");
        let broken = State::Broken {
            program: PathBuf::from("/opt/homebrew/bin/caffeinate2-tray"),
        };
        assert_eq!(
            status_line(&broken, None),
            "broken: /opt/homebrew/bin/caffeinate2-tray is missing\n"
        );
        let mut app = AppRecord {
            app: PathBuf::from("/Applications/caffeinate2.app"),
            registered: true,
            needs_approval: false,
        };
        assert_eq!(
            status_line(&State::Off, Some(&app)),
            "on, registered by caffeinate2.app (SMAppService)\n"
        );
        assert_eq!(
            status_line(&broken, Some(&app)),
            "broken: /opt/homebrew/bin/caffeinate2-tray is missing\n"
        );
        app.needs_approval = true;
        assert_eq!(
            status_line(&State::Off, Some(&app)),
            "off, registered by caffeinate2.app (SMAppService) but not allowed in System Settings \
             > General > Login Items & Extensions\n"
        );
        app.registered = false;
        app.needs_approval = false;
        assert_eq!(status_line(&State::On, Some(&app)), "on\n");
        assert_eq!(status_line(&State::Off, Some(&app)), "off\n");
    }

    // `status`: whether it runs, then the login item.
    #[test]
    fn status_says_running_and_start_at_login() {
        assert_eq!(
            status_text(Some(812), &State::On, None),
            "Running: yes (pid 812)\nStart at Login: on\n"
        );
        assert_eq!(
            status_text(None, &State::Off, None),
            "Running: no\nStart at Login: off\n"
        );
    }

    // `enable` with no tray beside caff: the installed app's own Start at Login, else the cask for a
    // Homebrew caff, else E170.
    #[test]
    fn on_without_a_tray_points_at_the_app() {
        let tray = PathBuf::from("/opt/homebrew/bin/caffeinate2-tray");
        let app = PathBuf::from("/Applications/caffeinate2.app");
        assert!(
            missing_tray_line(&tray, true, Some(&app))
                .starts_with("caff: /Applications/caffeinate2.app is installed: turn on Start at")
        );
        assert_eq!(
            missing_tray_line(&tray, true, None),
            "caff: Homebrew's caffeinate2 has no menu bar app. Install it with: brew install \
             --cask randomblock1/tap/caffeinate2-app\nthen turn on Start at Login in its menu.\n"
        );
        assert_eq!(
            missing_tray_line(&tray, false, None),
            error_line(&LoginItemError::TrayMissing(tray.clone()))
        );
    }

    // A missing tray has its own line; a failed write or launchctl is `caff: {error}`.
    #[test]
    fn e170_and_errors() {
        assert_eq!(
            error_line(&LoginItemError::TrayMissing(PathBuf::from(
                "/opt/homebrew/bin/caffeinate2-tray"
            ))),
            "caff: cannot find caffeinate2-tray next to caff (/opt/homebrew/bin/caffeinate2-tray).\n"
        );
        assert_eq!(
            error_line(&LoginItemError::Launchctl {
                status: 5,
                message: "Bootstrap failed: 5: Input/output error".to_owned()
            }),
            "caff: launchctl: Bootstrap failed: 5: Input/output error\n"
        );
        assert_eq!(
            error_line(&LoginItemError::Io(io::Error::other("/x/p.plist: denied"))),
            "caff: /x/p.plist: denied\n"
        );
    }
}
