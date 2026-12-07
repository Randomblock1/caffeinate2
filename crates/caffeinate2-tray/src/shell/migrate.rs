//! The one-time migration from 0.9, run at every release start before `Started`, and the repair
//! of a login item whose program is gone. Idempotent: once `config.toml` exists and the old
//! plist is gone and the login item runs a program that exists it does nothing.

use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use jiff::tz::TimeZone;

use super::login::{AppStatus, Login};
use crate::core::Level;
use caffeinate2_core::login_item::{self, LoginItem, LoginItemError, State};
use caffeinate2_core::settings::migrate::{self as settings_migrate, Migrated};

/// 0.9's launch agent plist, relative to the home directory.
pub const LEGACY_PLIST: &str = "Library/LaunchAgents/com.randomblock1.caffeinate2-tray.plist";

/// Moves the 0.9 `tray.toml` at `legacy_config` to `config` (once: only while `config` does not
/// exist), replaces the 0.9 plist under `home` with `login`'s login item, then repairs its launch
/// agent when it is broken. In the app the replacement is the app's own registration; a bare
/// binary writes the launch agent, keeping 0.9's program when that is still an executable file
/// (an agent that already exists is kept as it is). Each action logs one line through `log`.
pub fn migrate(
    config: &Path,
    legacy_config: &Path,
    home: &Path,
    login: &Login,
    log: &mut dyn FnMut(Level, String),
) {
    let app_id = |name: &str| settings_migrate::app_id_in_folders(name, Some(home));
    match settings_migrate::migrate(config, legacy_config, &TimeZone::system(), &app_id) {
        Migrated::Nothing => {}
        Migrated::Done { summary } => log(
            Level::Info,
            format!(
                "migrated the 0.9 settings to {}: {summary}",
                config.display()
            ),
        ),
        Migrated::Failed(e) => log(
            Level::Error,
            format!("could not migrate the 0.9 settings: {e}"),
        ),
    }
    migrate_plist(
        &home.join(LEGACY_PLIST),
        login,
        login_item::tray_program,
        log,
    );
    repair_plist(&login.agent, login_item::tray_program, log);
}

/// The 0.9 plist's label (`com.randomblock1.caffeinate2-tray`) differs from 1.0's
/// [`login_item::LABEL`], so `legacy` is never `item.plist` and deleting it never deletes the
/// login item just written. `default` is the program when 0.9's is gone (`tray_program`).
fn migrate_plist(
    legacy: &Path,
    login: &Login,
    default: impl FnOnce() -> Result<PathBuf, LoginItemError>,
    log: &mut dyn FnMut(Level, String),
) {
    if fs::symlink_metadata(legacy).is_err() {
        return;
    }
    let item = &login.agent;
    if let Some(app) = &login.app {
        // 0.9 started at login, so the app does: registered unless it already is (or the user
        // switched it off in System Settings, which is kept). Its launch agent is not written.
        let done = match app.status() {
            AppStatus::NotRegistered | AppStatus::NotFound => app.register(),
            AppStatus::Enabled | AppStatus::RequiresApproval => Ok(()),
        };
        if let Err(e) = done {
            log(
                Level::Error,
                format!("could not migrate the 0.9 login item: {e}"),
            );
            return;
        }
        remove_legacy(
            legacy,
            "migrated the 0.9 login item to the app's own login item".to_owned(),
            log,
        );
        return;
    }
    let kept = || {
        // A 1.0 login item already exists (`caff menu-bar enable`, perhaps just now): it is never
        // rewritten, even one that points elsewhere; only the 0.9 one goes.
        format!(
            "removed the 0.9 login item; kept the existing {}",
            item.plist.display()
        )
    };
    let done = if login_item::state(item) == State::Off {
        let old = login_item::program_of(legacy).filter(|p| executable(p));
        let program = match old.map_or_else(default, Ok) {
            Ok(program) => program,
            Err(e) => {
                log(
                    Level::Error,
                    format!("could not migrate the 0.9 login item: {e}"),
                );
                return;
            }
        };
        match login_item::write_new(item, &program) {
            Ok(()) => format!(
                "migrated the 0.9 login item to {} for {}",
                item.plist.display(),
                program.display()
            ),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => kept(),
            Err(e) => {
                log(Level::Error, format!("could not write the login item: {e}"));
                return;
            }
        }
    } else {
        kept()
    };
    remove_legacy(legacy, done, log);
}

/// Removes 0.9's plist, without `launchctl bootout`: this process may have been started by the old
/// label, and a bootout would quit it. launchd forgets the job at the next login.
fn remove_legacy(legacy: &Path, done: String, log: &mut dyn FnMut(Level, String)) {
    match fs::remove_file(legacy) {
        Ok(()) => log(Level::Info, done),
        Err(e) => log(
            Level::Error,
            format!("could not remove the 0.9 login item: {e}"),
        ),
    }
}

/// A broken login item (its program is gone: a `brew upgrade` or a moved build) points at
/// `program`, this tray, again; launchd reads it at the next login. Nothing else is touched.
pub(super) fn repair_plist(
    item: &LoginItem,
    program: impl FnOnce() -> Result<PathBuf, LoginItemError>,
    log: &mut dyn FnMut(Level, String),
) {
    let State::Broken { program: gone } = login_item::state(item) else {
        return;
    };
    let fixed = program().map_err(|e| e.to_string()).and_then(|p| {
        login_item::repair(item, &p)
            .map(|_| p)
            .map_err(|e| e.to_string())
    });
    match fixed {
        Ok(p) => log(
            Level::Info,
            format!(
                "repaired the login item: {} is gone, it now starts {}",
                gone.display(),
                p.display()
            ),
        ),
        Err(e) => log(
            Level::Error,
            format!("could not repair the login item: {e}"),
        ),
    }
}

fn executable(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};

    use super::{migrate_plist, repair_plist};
    use crate::shell::login::tests::FakeApp;
    use crate::shell::login::{AppStatus, Login};
    use caffeinate2_core::login_item::{self, LoginItem, LoginItemError};

    /// A temp home with a 0.9 plist for `program` and no 1.0 login item.
    fn home(name: &str, program: &Path) -> (PathBuf, PathBuf, LoginItem) {
        let d = std::env::temp_dir().join(format!("c2-migrate-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        let legacy = d.join(super::LEGACY_PLIST);
        fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        // `program_of` reads 0.9's plist as it reads 1.0's: only the program matters here.
        fs::write(&legacy, login_item::plist_text(program)).unwrap();
        let item = LoginItem {
            plist: d.join(format!("Library/LaunchAgents/{}.plist", login_item::LABEL)),
            launchctl: None,
            uid: 501,
        };
        (d, legacy, item)
    }

    // 0.9's program when it is still an executable file, else the default; with neither the 0.9
    // plist stays for a later start.
    #[test]
    fn t7_5_the_login_item_program() {
        let lines = |legacy: &Path, item: &LoginItem, default: Result<PathBuf, LoginItemError>| {
            let mut lines = Vec::new();
            let login = Login::agent(item.clone());
            migrate_plist(legacy, &login, || default, &mut |_, l| lines.push(l));
            lines
        };
        let homebrew = PathBuf::from("/opt/homebrew/bin/caffeinate2-tray");

        let (d, legacy, item) = home("default", Path::new("/gone/caffeinate2-tray"));
        let got = lines(&legacy, &item, Ok(homebrew.clone()));
        assert!(!legacy.exists(), "{got:?}");
        assert_eq!(login_item::program_of(&item.plist), Some(homebrew.clone()));
        assert!(got[0].contains("migrated the 0.9 login item"), "{got:?}");
        let _ = fs::remove_dir_all(d);

        let (d, legacy, item) = home("neither", Path::new("/gone/caffeinate2-tray"));
        let missing = LoginItemError::TrayMissing(PathBuf::from("/x/caffeinate2-tray"));
        let got = lines(&legacy, &item, Err(missing));
        assert!(legacy.exists(), "{got:?}");
        assert!(!item.plist.exists());
        assert!(got[0].contains("could not migrate"), "{got:?}");
        let _ = fs::remove_dir_all(d);

        let cargo = std::env::temp_dir().join(format!(
            "c2-migrate-{}-cargo/caffeinate2-tray",
            std::process::id()
        ));
        fs::create_dir_all(cargo.parent().unwrap()).unwrap();
        fs::write(&cargo, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&cargo, fs::Permissions::from_mode(0o755)).unwrap();
        let (d, legacy, item) = home("kept", &cargo);
        let got = lines(&legacy, &item, Ok(homebrew));
        assert!(!legacy.exists(), "{got:?}");
        assert_eq!(login_item::program_of(&item.plist), Some(cargo.clone()));
        let _ = fs::remove_dir_all(d);
        let _ = fs::remove_dir_all(cargo.parent().unwrap());
    }

    // In the app, 0.9's plist becomes the app's registration (one already there, or switched off
    // by the user, is kept), never a launch agent; a failed registration keeps 0.9's plist for a
    // later start.
    #[test]
    fn t7_5_in_the_app_the_0_9_login_item_becomes_the_app_service() {
        for (status, registers) in [
            (AppStatus::NotRegistered, true),
            (AppStatus::Enabled, false),
            (AppStatus::RequiresApproval, false),
        ] {
            let (d, legacy, item) = home("app", Path::new("/gone/caffeinate2-tray"));
            let app = FakeApp::new(status);
            let calls = std::rc::Rc::clone(&app.calls);
            let login = Login {
                agent: item.clone(),
                app: Some(Box::new(app)),
            };
            let mut lines = Vec::new();
            migrate_plist(
                &legacy,
                &login,
                || panic!("no program needed"),
                &mut |_, l| {
                    lines.push(l);
                },
            );
            assert!(!legacy.exists(), "{lines:?}");
            assert!(!item.plist.exists(), "no LaunchAgent in the app");
            assert_eq!(
                lines,
                ["migrated the 0.9 login item to the app's own login item"]
            );
            assert_eq!(calls.borrow().len(), usize::from(registers), "{status:?}");
            let _ = fs::remove_dir_all(d);
        }

        let (d, legacy, item) = home("appfail", Path::new("/gone/caffeinate2-tray"));
        let mut app = FakeApp::new(AppStatus::NotRegistered);
        app.fails = Some("Invalid signature");
        let login = Login {
            agent: item,
            app: Some(Box::new(app)),
        };
        let mut lines = Vec::new();
        migrate_plist(
            &legacy,
            &login,
            || panic!("no program needed"),
            &mut |_, l| {
                lines.push(l);
            },
        );
        assert!(legacy.exists());
        assert_eq!(
            lines,
            ["could not migrate the 0.9 login item: Invalid signature"]
        );
        let _ = fs::remove_dir_all(d);
    }

    // A login item whose program is gone is pointed at this tray; one that runs, or none, is
    // left alone; a tray that cannot be found leaves it broken and says so.
    #[test]
    fn t7_5_a_broken_login_item_is_repaired() {
        let lines = |item: &LoginItem, program: Result<PathBuf, LoginItemError>| {
            let mut lines = Vec::new();
            repair_plist(item, || program, &mut |_, l| lines.push(l));
            lines
        };
        let tray = std::env::current_exe().unwrap();
        let (d, legacy, item) = home("repair", Path::new("/gone/caffeinate2-tray"));
        fs::remove_file(&legacy).unwrap();
        assert_eq!(
            lines(&item, Ok(tray.clone())),
            Vec::<String>::new(),
            "no item"
        );
        login_item::write(&item, Path::new("/gone/caffeinate2-tray")).unwrap();
        let missing = LoginItemError::TrayMissing(PathBuf::from("/x/caffeinate2-tray"));
        let got = lines(&item, Err(missing));
        assert!(
            got[0].starts_with("could not repair the login item"),
            "{got:?}"
        );
        assert_eq!(
            login_item::program_of(&item.plist).as_deref(),
            Some(Path::new("/gone/caffeinate2-tray"))
        );
        let got = lines(&item, Ok(tray.clone()));
        assert_eq!(
            got,
            [format!(
                "repaired the login item: /gone/caffeinate2-tray is gone, it now starts {}",
                tray.display()
            )]
        );
        assert_eq!(login_item::state(&item), login_item::State::On);
        assert_eq!(
            lines(&item, Ok(PathBuf::from("/elsewhere"))),
            Vec::<String>::new()
        );
        let _ = fs::remove_dir_all(d);
    }
}
