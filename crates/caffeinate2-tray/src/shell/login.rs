//! Start at Login, two ways: inside `caffeinate2.app` the app registers itself with
//! `SMAppService.mainApp` ([`MainApp`], implemented in `appkit::service`), which shows it in System
//! Settings under its own name; as a bare binary (`cargo run`, a tarball) it writes the
//! launch agent plist of `caffeinate2_core::login_item`. [`Login`] picks one and keeps the other
//! out of the way, so the tray never starts twice at login.

use std::fmt;
use std::path::PathBuf;

use caffeinate2_core::login_item::{self, AppRecord, LoginItem, LoginItemError, State};

/// The `.app` bundle the running executable is in (`…/caffeinate2.app/Contents/MacOS/…`).
#[must_use]
pub(super) fn app_bundle() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    exe.ancestors()
        .find(|p| p.extension().is_some_and(|e| e == "app"))
        .map(PathBuf::from)
}

/// `SMAppService.status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppStatus {
    /// Not registered, or unregistered.
    NotRegistered,
    /// Registered and allowed: it starts at login.
    Enabled,
    /// Registered, but the user has switched it off in System Settings (or not yet allowed it).
    RequiresApproval,
    /// The app is not where the service can find it.
    NotFound,
}

/// `SMAppService.mainApp`: the running app bundle as its own login item. Main thread only.
pub trait MainApp {
    fn status(&self) -> AppStatus;
    /// `registerAndReturnError:`.
    ///
    /// # Errors
    /// The error's localized description.
    fn register(&self) -> Result<(), String>;
    /// `unregisterAndReturnError:`.
    ///
    /// # Errors
    /// The error's localized description.
    fn unregister(&self) -> Result<(), String>;
}

/// What the row says when macOS keeps the registered app from starting at login.
pub const NEEDS_APPROVAL: &str =
    "Allow caffeinate2 in System Settings → General → Login Items & Extensions";

/// The tray's login item: the launch agent, and the app's own registration when running from
/// `caffeinate2.app`.
pub struct Login {
    /// The launch agent plist; the only login item of a bare binary.
    pub agent: LoginItem,
    /// `SMAppService.mainApp`, when this tray runs from the app bundle.
    pub app: Option<Box<dyn MainApp>>,
}

impl fmt::Debug for Login {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Login")
            .field("agent", &self.agent)
            .field("app", &self.app.as_ref().map(|a| a.status()))
            .finish()
    }
}

impl Login {
    /// A bare binary's login item: the launch agent only.
    #[must_use]
    pub fn agent(agent: LoginItem) -> Login {
        Login { agent, app: None }
    }

    /// What `caff` should know of the app's own login item: `None` for a bare binary, or when the
    /// running app's bundle cannot be found. `bundle` is the running app (`app_bundle`).
    #[must_use]
    pub fn app_record(&self, bundle: Option<PathBuf>) -> Option<AppRecord> {
        let status = self.app.as_ref()?.status();
        Some(AppRecord {
            app: bundle?,
            registered: matches!(status, AppStatus::Enabled | AppStatus::RequiresApproval),
            needs_approval: status == AppStatus::RequiresApproval,
        })
    }

    /// The Start at Login checkbox: the app is registered (even awaiting approval), or a
    /// launch agent plist exists.
    #[must_use]
    pub fn present(&self) -> bool {
        let registered = self.app.as_ref().is_some_and(|app| {
            matches!(
                app.status(),
                AppStatus::Enabled | AppStatus::RequiresApproval
            )
        });
        registered || login_item::state(&self.agent) != State::Off
    }

    /// Turns Start at Login on or off: whether it is on afterwards, and the error text if the
    /// change failed (or, on, if macOS still needs the user's approval). `program` is the tray a
    /// launch agent should start (`login_item::tray_program`).
    ///
    /// In the app, on registers it and off unregisters it; both remove a launch agent plist, which
    /// would start the tray a second time. The plist is only removed, never booted out: this very
    /// process may be its job. A bare binary writes or removes the plist; a working one, even for
    /// another path, is kept, and a broken one is pointed at `program`.
    pub fn set(
        &self,
        on: bool,
        program: impl FnOnce() -> Result<PathBuf, LoginItemError>,
    ) -> (bool, Option<String>) {
        let Some(app) = &self.app else {
            let result = self.set_agent(on, program);
            return (self.present(), result.err());
        };
        let status = app.status();
        let mut result = match (on, status) {
            (true, AppStatus::Enabled)
            | (false, AppStatus::NotRegistered | AppStatus::NotFound) => Ok(()),
            (true, AppStatus::RequiresApproval) => Err(NEEDS_APPROVAL.to_owned()),
            (true, _) => app.register(),
            (false, _) => app.unregister(),
        };
        if result.is_ok() && on && app.status() == AppStatus::RequiresApproval {
            result = Err(NEEDS_APPROVAL.to_owned());
        }
        if let Err(e) = login_item::remove(&self.agent) {
            result = result.and(Err(e.to_string()));
        }
        (self.present(), result.err())
    }

    fn set_agent(
        &self,
        on: bool,
        program: impl FnOnce() -> Result<PathBuf, LoginItemError>,
    ) -> Result<(), String> {
        let item = &self.agent;
        if !on {
            return login_item::remove(item).map_err(|e| e.to_string());
        }
        if login_item::state(item) == State::On {
            return Ok(());
        }
        program()
            .map_err(|e| describe(&e))
            .and_then(|program| login_item::write(item, &program).map_err(|e| e.to_string()))
    }
}

fn describe(e: &LoginItemError) -> String {
    match e {
        LoginItemError::TrayMissing(path) => format!("{} is missing", path.display()),
        LoginItemError::Io(e) => e.to_string(),
        LoginItemError::Launchctl { message, .. } => message.clone(),
    }
}

#[cfg(test)]
pub(super) mod tests {
    use std::cell::RefCell;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::rc::Rc;

    use super::{AppStatus, Login, MainApp, NEEDS_APPROVAL};
    use caffeinate2_core::login_item::{self, LoginItem, State};

    /// A stand-in `SMAppService.mainApp`: its status, what a register leaves it at, and the calls.
    #[derive(Debug)]
    pub(in crate::shell) struct FakeApp {
        pub(in crate::shell) status: RefCell<AppStatus>,
        pub(in crate::shell) registers_to: AppStatus,
        pub(in crate::shell) fails: Option<&'static str>,
        pub(in crate::shell) calls: Rc<RefCell<Vec<&'static str>>>,
    }

    impl FakeApp {
        pub(in crate::shell) fn new(status: AppStatus) -> FakeApp {
            FakeApp {
                status: RefCell::new(status),
                registers_to: AppStatus::Enabled,
                fails: None,
                calls: Rc::default(),
            }
        }
    }

    impl MainApp for FakeApp {
        fn status(&self) -> AppStatus {
            *self.status.borrow()
        }

        fn register(&self) -> Result<(), String> {
            self.calls.borrow_mut().push("register");
            if let Some(e) = self.fails {
                return Err(e.to_owned());
            }
            *self.status.borrow_mut() = self.registers_to;
            Ok(())
        }

        fn unregister(&self) -> Result<(), String> {
            self.calls.borrow_mut().push("unregister");
            if let Some(e) = self.fails {
                return Err(e.to_owned());
            }
            *self.status.borrow_mut() = AppStatus::NotRegistered;
            Ok(())
        }
    }

    pub(in crate::shell) fn temp_agent(name: &str) -> (PathBuf, LoginItem) {
        let d = std::env::temp_dir().join(format!("c2-login-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        let item = LoginItem {
            plist: d.join(format!("LaunchAgents/{}.plist", login_item::LABEL)),
            launchctl: None,
            uid: 501,
        };
        (d, item)
    }

    fn tray() -> PathBuf {
        std::env::current_exe().unwrap()
    }

    // The record `caff` reads: only inside the app, registered even while awaiting approval.
    #[test]
    fn the_app_records_its_registration_for_caff() {
        let (d, agent) = temp_agent("record");
        let bundle = || Some(PathBuf::from("/Applications/caffeinate2.app"));
        assert_eq!(Login::agent(agent.clone()).app_record(bundle()), None);
        let app = FakeApp::new(AppStatus::NotRegistered);
        let login = Login {
            agent,
            app: Some(Box::new(app)),
        };
        let record = |login: &Login| login.app_record(bundle()).unwrap();
        assert!(!record(&login).registered);
        assert_eq!(login.app_record(None), None, "no bundle, no record");
        login.set(true, || Ok(tray()));
        assert!(record(&login).starts());
        let fake = login.app.as_ref().unwrap();
        assert_eq!(fake.status(), AppStatus::Enabled);
        let _ = fs::remove_dir_all(d);
    }

    // In the app: on registers and off unregisters; a launch agent plist goes either way; a
    // registration macOS has not allowed is on, with the approval row.
    #[test]
    fn in_the_app_start_at_login_is_the_app_service() {
        let (d, agent) = temp_agent("app");
        login_item::write(&agent, Path::new("/gone/caffeinate2-tray")).unwrap();
        let app = FakeApp::new(AppStatus::NotRegistered);
        let calls = Rc::clone(&app.calls);
        let login = Login {
            agent: agent.clone(),
            app: Some(Box::new(app)),
        };
        assert!(login.present(), "the old plist counts until it goes");
        assert_eq!(login.set(true, || Ok(tray())), (true, None));
        assert_eq!(login_item::state(&agent), State::Off);
        assert_eq!(login.set(true, || Ok(tray())), (true, None));
        assert_eq!(login.set(false, || Ok(tray())), (false, None));
        assert_eq!(login.set(false, || Ok(tray())), (false, None));
        assert_eq!(*calls.borrow(), ["register", "unregister"]);

        let mut app = FakeApp::new(AppStatus::NotRegistered);
        app.registers_to = AppStatus::RequiresApproval;
        let login = Login {
            agent: agent.clone(),
            app: Some(Box::new(app)),
        };
        assert_eq!(
            login.set(true, || Ok(tray())),
            (true, Some(NEEDS_APPROVAL.to_owned()))
        );

        let mut app = FakeApp::new(AppStatus::NotFound);
        app.fails = Some("Operation not permitted");
        let login = Login {
            agent,
            app: Some(Box::new(app)),
        };
        assert_eq!(
            login.set(true, || Ok(tray())),
            (false, Some("Operation not permitted".to_owned()))
        );
        let _ = fs::remove_dir_all(d);
    }

    // A bare binary: on writes the plist for this tray (or repoints a broken one) and keeps a
    // working one; off removes it.
    #[test]
    fn a_bare_binary_writes_the_launch_agent() {
        let (d, agent) = temp_agent("bare");
        let login = Login::agent(agent.clone());
        assert!(!login.present());
        assert_eq!(login.set(true, || Ok(tray())), (true, None));
        assert_eq!(login_item::program_of(&agent.plist), Some(tray()));
        login_item::write(&agent, Path::new("/gone/caffeinate2-tray")).unwrap();
        assert_eq!(login.set(true, || Ok(tray())), (true, None));
        assert_eq!(login_item::program_of(&agent.plist), Some(tray()));
        assert_eq!(
            login.set(true, || Ok(PathBuf::from("/elsewhere"))),
            (true, None),
            "kept"
        );
        assert_eq!(login_item::program_of(&agent.plist), Some(tray()));
        assert_eq!(login.set(false, || Ok(tray())), (false, None));
        assert!(!agent.plist.exists());
        let _ = fs::remove_dir_all(d);
    }
}
