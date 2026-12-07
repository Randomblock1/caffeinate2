//! `--drop-root`, as 0.9.0 has it: under sudo, the utility runs as the invoking user
//! (`SUDO_UID`, `SUDO_GID`, the groups of `SUDO_USER`) with that user's `HOME`, `USER`, `LOGNAME`
//! and `SHELL`. Which user is decided before the fork ([`target`]); the switch happens in the
//! launched pid, just before the exec ([`switch`]), so the holder keeps its credentials.

use std::ffi::{OsStr, OsString, c_int};
use std::os::unix::ffi::{OsStrExt, OsStringExt};

use caffeinate2_sys::dropin::ExecEnv;
use caffeinate2_sys::log;
use caffeinate2_sys::user::{self, Passwd};

/// Who the utility runs as.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DropTo {
    pub uid: u32,
    pub gid: u32,
    /// `SUDO_USER`, whose groups the utility gets; without it, only `gid`.
    pub user: Option<OsString>,
}

/// What `--drop-root` comes to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// Run the utility as this user.
    Drop(DropTo),
    /// Nothing to drop (not root): this warning, then the run goes on as it is.
    Nothing(String),
    /// Refused: this message, exit 1, nothing runs.
    Refuse(String),
}

/// The environment `--drop-root` reads, and this process's ids.
#[derive(Debug, Clone, Default)]
pub struct Ids<'a> {
    pub euid: u32,
    pub uid: u32,
    pub gid: u32,
    pub sudo_uid: Option<&'a OsStr>,
    pub sudo_gid: Option<&'a OsStr>,
    pub sudo_user: Option<&'a OsStr>,
}

/// 0.9.0's rules: not root, warn and run as is; `SUDO_UID` and `SUDO_GID` only together (a
/// half-set pair would drop only halfway); without them, the real ids, unless those are root
/// too (nothing would be dropped while the flag says it is).
#[must_use]
pub fn target(ids: &Ids<'_>) -> Target {
    if ids.euid != 0 {
        return Target::Nothing(
            "caffeinate2: --drop-root: not running as root, nothing to drop\n".to_owned(),
        );
    }
    let number = |name: &str, value: &OsStr| {
        std::str::from_utf8(value.as_bytes())
            .ok()
            .and_then(|v| v.parse::<u32>().ok())
            .ok_or_else(|| {
                format!(
                    "caffeinate2: --drop-root: {name} is not a number: {}\n",
                    value.to_string_lossy()
                )
            })
    };
    let (uid, gid) = match (ids.sudo_uid, ids.sudo_gid) {
        (Some(u), Some(g)) => match (number("SUDO_UID", u), number("SUDO_GID", g)) {
            (Ok(u), Ok(g)) => (u, g),
            (Err(e), _) | (_, Err(e)) => return Target::Refuse(e),
        },
        (None, None) if ids.uid == 0 => {
            return Target::Refuse(
                "caffeinate2: --drop-root needs sudo: SUDO_UID and SUDO_GID are not set and \
                 this process is root\n"
                    .to_owned(),
            );
        }
        (None, None) => (ids.uid, ids.gid),
        _ => {
            return Target::Refuse(
                "caffeinate2: --drop-root needs SUDO_UID and SUDO_GID together; only one is set\n"
                    .to_owned(),
            );
        }
    };
    Target::Drop(DropTo {
        uid,
        gid,
        user: ids.sudo_user.filter(|u| !u.is_empty()).map(OsStr::to_owned),
    })
}

/// The supplementary groups to set: `gid` first (files the utility creates get it), each group
/// once, at most `max` (the kernel's limit, which `setgroups` enforces; `initgroups` cuts the
/// same way).
#[must_use]
pub fn cap_groups(groups: &[u32], gid: u32, max: usize) -> Vec<u32> {
    let mut capped = vec![gid];
    for &g in groups {
        if !capped.contains(&g) {
            capped.push(g);
        }
    }
    capped.truncate(max.max(1));
    capped
}

/// The utility's environment as this user's: this one without `HOME`, `USER`, `LOGNAME` and
/// `SHELL`, then those from the entry (an empty home keeps the current `HOME`, an empty shell
/// is `/bin/sh`). `SUDO_*` and `PATH` stay, as sudo leaves them.
#[must_use]
pub fn login_env(
    current: impl IntoIterator<Item = (OsString, OsString)>,
    pw: &Passwd,
) -> Vec<OsString> {
    const SET: [&str; 4] = ["HOME", "USER", "LOGNAME", "SHELL"];
    let mut home = None;
    let mut env: Vec<OsString> = Vec::new();
    for (key, value) in current {
        if key == "HOME" {
            home = Some(value);
            continue;
        }
        if SET.iter().any(|k| key == *k) {
            continue;
        }
        env.push(entry(&key, &value));
    }
    let home = if pw.home.is_empty() {
        home
    } else {
        Some(pw.home.clone())
    };
    if let Some(home) = home {
        env.push(entry("HOME".as_ref(), &home));
    }
    env.push(entry("USER".as_ref(), &pw.name));
    env.push(entry("LOGNAME".as_ref(), &pw.name));
    let shell: &OsStr = if pw.shell.is_empty() {
        "/bin/sh".as_ref()
    } else {
        &pw.shell
    };
    env.push(entry("SHELL".as_ref(), shell));
    env
}

fn entry(key: &OsStr, value: &OsStr) -> OsString {
    let mut bytes = key.as_bytes().to_vec();
    bytes.push(b'=');
    bytes.extend_from_slice(value.as_bytes());
    OsString::from_vec(bytes)
}

/// In the launched pid, before the exec: becomes `to` and gives the utility's environment.
///
/// # Errors
/// 126 (the utility cannot run) once the failed call is on stderr.
pub fn switch(to: &DropTo) -> Result<ExecEnv, c_int> {
    let login = user::passwd(to.uid);
    if login.is_none() {
        log::write_stderr(
            format!(
                "caffeinate2: --drop-root: no user database entry for uid {}; the command keeps \
                 HOME, USER, LOGNAME and SHELL\n",
                to.uid
            )
            .as_bytes(),
        );
    }
    // The directory service may start threads here; this process execs next.
    let groups = to
        .user
        .as_deref()
        .and_then(|name| user::group_list(name, to.gid))
        .unwrap_or_default();
    let groups = cap_groups(&groups, to.gid, user::ngroups_max());
    if let Err(e) = user::become_user(&groups, to.gid, to.uid) {
        log::write_stderr(
            format!(
                "caffeinate2: --drop-root: {} to uid {} gid {}: {}\n",
                e.call, to.uid, to.gid, e.error
            )
            .as_bytes(),
        );
        return Err(126);
    }
    Ok(match login {
        Some(pw) => ExecEnv::Only(login_env(std::env::vars_os(), &pw)),
        None => ExecEnv::Inherit,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids<'a>(euid: u32, uid: u32, sudo: Option<(&'a str, &'a str)>) -> Ids<'a> {
        Ids {
            euid,
            uid,
            gid: 20,
            sudo_uid: sudo.map(|(u, _)| u.as_ref()),
            sudo_gid: sudo.map(|(_, g)| g.as_ref()),
            sudo_user: Some("ann".as_ref()),
        }
    }

    #[test]
    fn not_root_is_a_warning() {
        assert_eq!(
            target(&ids(501, 501, Some(("501", "20")))),
            Target::Nothing(
                "caffeinate2: --drop-root: not running as root, nothing to drop\n".into()
            )
        );
    }

    #[test]
    fn under_sudo_the_invoking_user() {
        assert_eq!(
            target(&ids(0, 0, Some(("501", "20")))),
            Target::Drop(DropTo {
                uid: 501,
                gid: 20,
                user: Some("ann".into())
            })
        );
    }

    #[test]
    fn half_set_or_bad_ids_are_refused() {
        let half = Ids {
            sudo_gid: None,
            ..ids(0, 0, Some(("501", "20")))
        };
        assert!(matches!(target(&half), Target::Refuse(m) if m.contains("together")));
        assert!(
            matches!(target(&ids(0, 0, Some(("x", "20")))), Target::Refuse(m) if m.contains("SUDO_UID is not a number: x"))
        );
        assert!(
            matches!(target(&ids(0, 0, Some(("501", "-1")))), Target::Refuse(m) if m.contains("SUDO_GID"))
        );
    }

    #[test]
    fn root_without_sudo_is_refused_and_setuid_drops_to_the_real_ids() {
        assert!(matches!(target(&ids(0, 0, None)), Target::Refuse(m) if m.contains("needs sudo")));
        assert_eq!(
            target(&Ids {
                sudo_user: None,
                ..ids(0, 501, None)
            }),
            Target::Drop(DropTo {
                uid: 501,
                gid: 20,
                user: None
            })
        );
    }

    #[test]
    fn groups_put_the_primary_first_once_and_fit_the_kernel() {
        assert_eq!(cap_groups(&[12, 20, 61], 20, 16), [20, 12, 61]);
        assert_eq!(cap_groups(&[], 20, 16), [20]);
        let many: Vec<u32> = (100..120).collect();
        let capped = cap_groups(&many, 20, 16);
        assert_eq!(capped.len(), 16);
        assert_eq!(capped[0], 20);
    }

    #[test]
    fn the_login_environment_is_the_user_s() {
        let pw = Passwd {
            name: "ann".into(),
            gid: 20,
            home: "/Users/ann".into(),
            shell: "/bin/zsh".into(),
        };
        let current = [
            ("PATH", "/usr/bin"),
            ("HOME", "/var/root"),
            ("USER", "root"),
            ("SUDO_USER", "ann"),
            ("SHELL", "/bin/sh"),
        ]
        .map(|(k, v)| (OsString::from(k), OsString::from(v)));
        assert_eq!(
            login_env(current.clone(), &pw),
            [
                "PATH=/usr/bin",
                "SUDO_USER=ann",
                "HOME=/Users/ann",
                "USER=ann",
                "LOGNAME=ann",
                "SHELL=/bin/zsh"
            ]
            .map(OsString::from)
        );
        // An entry without a home keeps the current HOME; without a shell, /bin/sh.
        let bare = Passwd {
            home: OsString::new(),
            shell: OsString::new(),
            ..pw
        };
        let env = login_env(current, &bare);
        assert!(env.contains(&OsString::from("HOME=/var/root")));
        assert!(env.contains(&OsString::from("SHELL=/bin/sh")));
    }
}
