//! [`Context`]: what every `caff` verb needs that only the binary knows. `caff`
//! (`crates/caffeinate2/src/bin/caff.rs`) builds it from the run-time [`Selection`] and passes it
//! to run mode and to each verb's `main`.

use std::path::{Path, PathBuf};

use crate::login_item::LoginItem;
use crate::settings;
use caffeinate2_sys::paths::{Instance, Selection, UserPaths};

/// The helper instance, the user's files and the login item of one `caff` run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Context {
    /// The helper `-e`, `status` and `helper` talk to.
    pub instance: Instance,
    /// The settings file (`[lid_closed]` for `-e`, `config.path` for `status`), with
    /// `CAFF_CONFIG` applied, and the tray lock.
    pub user: UserPaths,
    /// The menu bar app's login item (`menu-bar`, `status`'s `menu_bar.login_item`).
    pub login_item: LoginItem,
    /// The user's home, looked up once per run (`getpwuid_r`): `status` reads `~/Applications`
    /// and shortens paths with it. `None` leaves both out.
    pub home: Option<PathBuf>,
}

impl Context {
    /// The context of `selection` for the user with this `home` (`getpwuid_r(getuid())`, never
    /// `$HOME`) and `uid`.
    #[must_use]
    pub fn new(selection: &Selection, home: &Path, uid: u32) -> Context {
        Context {
            instance: selection.instance(),
            user: {
                let mut user = selection.user_paths(home);
                user.config = settings::config_path(&user.config);
                user
            },
            login_item: LoginItem::of(selection, home, uid),
            home: Some(home.to_owned()),
        }
    }

    /// The DEV context under `dir` (`$D`): the DEV helper, `$D/tray/` and a login item launchd is
    /// never told about.
    #[must_use]
    pub fn dev(dir: &Path, uid: u32) -> Context {
        Context::new(&Selection::Dev(dir.to_owned()), dir, uid)
    }
}
