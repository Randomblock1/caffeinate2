//! `caffeinate2_sys::paths`: which instance a process runs as ([`Selection`], chosen at run time),
//! the `Instance` type, a plain struct of the helper's paths and names, the PROD paths and the DEV
//! ones under `$D` (`/tmp/caffeinate2-dev-<uid>` unless `CAFF_INSTANCE_DIR` names another
//! directory) with the 103-byte socket-path limit, and the config and tray-lock paths, which
//! follow the same PROD/DEV split.
//!
//! Only the bins call [`Selection::current`]; everything below them takes the values it gives, so
//! tests build DEV values on temp directories and never reach PROD. PROD's dangerous effects are
//! guarded at run time too: the `SleepDisabled` setter, the explicit sleep and the installer refuse
//! unless the process is root, and the daemon runs PROD only as root under launchd.

use std::ffi::{OsStr, OsString};
use std::fs::{self, DirBuilder};
use std::io;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// The environment variable that points any build, debug or release, at a DEV instance rooted in
/// that directory.
pub const INSTANCE_DIR_ENV: &str = "CAFF_INSTANCE_DIR";

/// The option every bin but the drop-in takes, equivalent to [`INSTANCE_DIR_ENV`] and taking its
/// place when both are given.
pub const INSTANCE_DIR_FLAG: &str = "--instance-dir";

/// [`take_instance_dir`]'s error: the option has no value or is given twice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BadInstanceDir;

/// Takes [`INSTANCE_DIR_FLAG`] (`--instance-dir DIR` or `--instance-dir=DIR`) out of `args`, for
/// the bins that parse their arguments by hand.
///
/// # Errors
/// It has no value or is given twice; the caller prints its usage.
pub fn take_instance_dir(args: &mut Vec<OsString>) -> Result<Option<OsString>, BadInstanceDir> {
    let mut found = None;
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_bytes();
        let value = if arg == INSTANCE_DIR_FLAG.as_bytes() {
            if i + 1 >= args.len() {
                return Err(BadInstanceDir);
            }
            args.remove(i);
            args.remove(i)
        } else if let Some(v) = arg
            .strip_prefix(INSTANCE_DIR_FLAG.as_bytes())
            .and_then(|v| v.strip_prefix(b"="))
        {
            let v = OsStr::from_bytes(v).to_os_string();
            args.remove(i);
            v
        } else {
            i += 1;
            continue;
        };
        if found.replace(value).is_some() {
            return Err(BadInstanceDir);
        }
    }
    Ok(found)
}

/// The longest socket path `bind` and `connect` accept: `sun_path[104]` less its NUL
/// (`sys/un.h`).
pub const MAX_SOCKET_PATH: usize = 103;

/// Which instance a process runs as. Release builds run PROD and debug builds DEV in `$D`, unless
/// `CAFF_INSTANCE_DIR` names a DEV directory; the choice is made at run time, so every build
/// compiles and lints every path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Selection {
    /// The installed helper, the user's real settings and the real login item.
    Prod,
    /// A DEV instance rooted at `$D`.
    Dev(PathBuf),
}

impl Selection {
    /// `CAFF_INSTANCE_DIR` when set and not empty (made absolute against the working directory),
    /// else PROD in release builds and [`dev_dir`] of `uid` in debug builds.
    #[must_use]
    pub fn current(uid: u32) -> Selection {
        Selection::with_dir(None, uid)
    }

    /// [`Selection::current`], with `dir` (the [`INSTANCE_DIR_FLAG`] option), when given and not
    /// empty, in place of `CAFF_INSTANCE_DIR`.
    #[must_use]
    pub fn with_dir(dir: Option<OsString>, uid: u32) -> Selection {
        let dir = dir
            .filter(|d| !d.is_empty())
            .or_else(|| std::env::var_os(INSTANCE_DIR_ENV));
        Selection::choose(dir, cfg!(debug_assertions), uid)
    }

    /// [`Selection::current`] over its inputs.
    fn choose(dir: Option<OsString>, debug: bool, uid: u32) -> Selection {
        match dir.filter(|d| !d.is_empty()) {
            Some(dir) => {
                let dir = PathBuf::from(dir);
                Selection::Dev(std::path::absolute(&dir).unwrap_or(dir))
            }
            None if debug => Selection::Dev(dev_dir(uid)),
            None => Selection::Prod,
        }
    }

    /// Whether this is PROD.
    #[must_use]
    pub const fn is_prod(&self) -> bool {
        matches!(self, Selection::Prod)
    }

    /// The helper instance.
    #[must_use]
    pub fn instance(&self) -> Instance {
        match self {
            Selection::Prod => Instance::prod(),
            Selection::Dev(dir) => Instance::dev(dir),
        }
    }

    /// The config file and tray lock; PROD's are under `home`.
    #[must_use]
    pub fn user_paths(&self, home: &Path) -> UserPaths {
        match self {
            Selection::Prod => UserPaths::prod(home),
            Selection::Dev(dir) => UserPaths::dev(dir),
        }
    }
}

/// The helper's paths and names for one instance. Every daemon, client and install function takes
/// one, so nothing below the bins chooses between PROD and DEV.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Instance {
    /// The listening socket clients connect to.
    pub socket: PathBuf,
    /// The durable ownership record.
    pub record: PathBuf,
    /// What differs between PROD and DEV.
    pub kind: InstanceKind,
}

/// The PROD/DEV differences that are more than a path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstanceKind {
    /// The installed helper: the daemon runs as root under launchd, which owns the socket, and the
    /// real `SleepDisabled`, power and thermal state are used.
    Prod {
        /// The launchd label, used as `system/<label>`.
        label: &'static str,
        /// The plist in `/Library/LaunchDaemons`.
        plist: PathBuf,
        /// The installed helper binary.
        binary: PathBuf,
    },
    /// Debug bins, `CAFF_INSTANCE_DIR` and tests: the daemon runs as the user, binds the socket
    /// itself, admits only its own uid, and reads and writes the fake files in `fakes`
    /// (`SleepDisabled`, `power`, `thermal`). `install` and `uninstall` exit 64.
    Dev {
        /// `$D/fake`.
        fakes: PathBuf,
    },
}

impl Instance {
    /// The installed helper: the socket launchd creates, the record in `/var/db`, the launchd job.
    #[must_use]
    pub fn prod() -> Instance {
        Instance {
            socket: PathBuf::from("/var/run/caffeinate2-helper.sock"),
            record: PathBuf::from("/var/db/caffeinate2-helper.owned"),
            kind: InstanceKind::Prod {
                label: "com.randomblock1.caffeinate2.helper",
                plist: PathBuf::from(
                    "/Library/LaunchDaemons/com.randomblock1.caffeinate2.helper.plist",
                ),
                binary: PathBuf::from("/Library/PrivilegedHelperTools/caffeinate2-helper"),
            },
        }
    }

    /// The DEV instance rooted at `dir`: `$D` for the DEV bins, a short temp directory for
    /// in-process tests.
    #[must_use]
    pub fn dev(dir: &Path) -> Instance {
        Instance {
            socket: dir.join("helper.sock"),
            record: dir.join("owned"),
            kind: InstanceKind::Dev {
                fakes: dir.join("fake"),
            },
        }
    }

    /// `prod` or `dev`: the greeting's `instance=` and the label in the daemon's log.
    #[must_use]
    pub const fn name(&self) -> &'static str {
        match self.kind {
            InstanceKind::Prod { .. } => "prod",
            InstanceKind::Dev { .. } => "dev",
        }
    }

    /// Whether the socket path fits `sun_path`. The DEV daemon refuses to start when it does not,
    /// which only a long `CAFF_INSTANCE_DIR` can cause.
    #[must_use]
    pub fn socket_path_fits(&self) -> bool {
        self.socket.as_os_str().len() <= MAX_SOCKET_PATH
    }
}

/// Whether the record exists (`lstat` succeeds).
#[must_use]
pub fn record_present(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

/// Whether the record claims a disable of the helper's: present and not stamped `cleared`. The
/// helper stamps `cleared` only after a confirmed 0, so a record left behind by a failed unlink
/// is not ownership. Anything else that is present (`set`, unreadable, malformed) counts, as the
/// helper itself trusts it. World-readable in PROD, so clients use this to detect a stranded
/// disable while the helper is down, and the tray shows it as `owned`.
#[must_use]
pub fn record_claims_ownership(path: &Path) -> bool {
    use std::io::Read as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    if !record_present(path) {
        return false;
    }
    let mut head = [0u8; 8];
    let read = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .and_then(|mut f| f.read(&mut head));
    !matches!(read, Ok(n) if head[..n].starts_with(b"cleared "))
}

/// The default `$D` of `uid`: `/tmp/caffeinate2-dev-<uid>`, short enough that the socket path
/// always fits `sun_path`.
#[must_use]
pub fn dev_dir(uid: u32) -> PathBuf {
    PathBuf::from(format!("/tmp/caffeinate2-dev-{uid}"))
}

/// Makes `$D` (mode `0700`) when it is missing, and checks that it is this user's own: a
/// directory, not a symlink, owned by the effective uid and writable by nobody else. `$D` sits in
/// world-writable `/tmp`, so another user could have made it first.
///
/// # Errors
/// The failed `mkdir` or `lstat`, or `PermissionDenied` when the directory is not this user's.
pub fn prepare_dev_dir(dir: &Path) -> io::Result<()> {
    match DirBuilder::new().mode(0o700).create(dir) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
        _ => {}
    }
    let meta = fs::symlink_metadata(dir)?;
    let euid = crate::user::euid();
    if !meta.is_dir() || meta.uid() != euid || meta.permissions().mode() & 0o022 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "{} is not a directory of uid {euid} that only it can write",
                dir.display()
            ),
        ));
    }
    Ok(())
}

/// The per-user files of the tray and `caff`: the settings file, 0.9's settings file and the
/// tray's single-instance lock, from [`Selection::user_paths`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserPaths {
    /// `config.toml`, before `CAFF_CONFIG` (`caffeinate2_core::settings::config_path`).
    pub config: PathBuf,
    /// 0.9's `tray.toml`, which the tray moves to `config` once.
    pub legacy_config: PathBuf,
    /// `tray.lock`, 0.9's path, so 1.0 never runs beside a 0.9 tray.
    pub tray_lock: PathBuf,
    /// `caff start`'s session records, one `<id>.json` per detached session.
    pub sessions: PathBuf,
    /// `login-item.json`: `caffeinate2.app`'s record of its own login item
    /// (`caffeinate2_core::login_item::AppRecord`).
    pub login_app: PathBuf,
}

impl UserPaths {
    /// The user's files in `~/Library/Application Support/caffeinate2`.
    #[must_use]
    pub fn prod(home: &Path) -> UserPaths {
        UserPaths::in_dir(&home.join("Library/Application Support/caffeinate2"))
    }

    /// DEV's files under `$D/tray/`.
    #[must_use]
    pub fn dev(dir: &Path) -> UserPaths {
        UserPaths::in_dir(&dir.join("tray"))
    }

    fn in_dir(dir: &Path) -> UserPaths {
        UserPaths {
            config: dir.join("config.toml"),
            legacy_config: dir.join("tray.toml"),
            tray_lock: dir.join("tray.lock"),
            sessions: dir.join("sessions"),
            login_app: dir.join("login-item.json"),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::{
        BadInstanceDir, Instance, InstanceKind, Selection, UserPaths, dev_dir, prepare_dev_dir,
        record_claims_ownership, take_instance_dir,
    };

    // A record stamped `cleared` (left by a failed unlink) is not ownership; `set`, torn or
    // empty records are, as the helper trusts them.
    #[test]
    fn a_cleared_record_claims_no_ownership() {
        let d = std::env::temp_dir().join(format!("c2-claims-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let rec = d.join("owned");
        assert!(!record_claims_ownership(&rec), "absent");
        for (text, owned) in [
            ("set E439776D-C38C-469D-B10C-420E713AA774\n", true),
            ("set -\n", true),
            ("", true),
            ("se", true),
            ("cleared -\n", false),
            ("cleared E439776D-C38C-469D-B10C-420E713AA774\n", false),
        ] {
            std::fs::write(&rec, text).unwrap();
            assert_eq!(record_claims_ownership(&rec), owned, "{text:?}");
        }
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn the_instance_dir_option_is_taken_out_of_the_arguments() {
        let take = |v: &[&str]| {
            let mut args: Vec<std::ffi::OsString> = v.iter().map(Into::into).collect();
            take_instance_dir(&mut args).map(|dir| {
                let rest: Vec<String> = args
                    .iter()
                    .map(|a| a.to_string_lossy().into_owned())
                    .collect();
                (dir.map(|d| d.to_string_lossy().into_owned()), rest)
            })
        };
        assert_eq!(take(&[]), Ok((None, vec![])));
        assert_eq!(
            take(&["--instance-dir", "/tmp/x", "install"]),
            Ok((Some("/tmp/x".to_owned()), vec!["install".to_owned()]))
        );
        assert_eq!(
            take(&["--version", "--instance-dir=/tmp/y"]),
            Ok((Some("/tmp/y".to_owned()), vec!["--version".to_owned()]))
        );
        assert_eq!(take(&["--instance-dir"]), Err(BadInstanceDir));
        assert_eq!(
            take(&["--instance-dir=a", "--instance-dir", "b"]),
            Err(BadInstanceDir)
        );
        assert_eq!(
            take(&["--instance-dirx"]),
            Ok((None, vec!["--instance-dirx".to_owned()]))
        );
    }

    #[test]
    fn sec2_2_dev_paths() {
        let d = dev_dir(501);
        assert_eq!(d, Path::new("/tmp/caffeinate2-dev-501"));
        let inst = Instance::dev(&d);
        assert_eq!(
            inst.socket,
            Path::new("/tmp/caffeinate2-dev-501/helper.sock")
        );
        assert_eq!(inst.record, Path::new("/tmp/caffeinate2-dev-501/owned"));
        assert_eq!(
            inst.kind,
            InstanceKind::Dev {
                fakes: PathBuf::from("/tmp/caffeinate2-dev-501/fake")
            }
        );
        assert_eq!(inst.name(), "dev");
        let user = UserPaths::dev(&d);
        assert_eq!(
            user.config,
            Path::new("/tmp/caffeinate2-dev-501/tray/config.toml")
        );
        assert_eq!(
            user.legacy_config,
            Path::new("/tmp/caffeinate2-dev-501/tray/tray.toml")
        );
        assert_eq!(
            user.tray_lock,
            Path::new("/tmp/caffeinate2-dev-501/tray/tray.lock")
        );
    }

    // The default `$D` fits `sun_path` for every uid, whatever the user's name; only a long
    // `CAFF_INSTANCE_DIR` can be too long.
    #[test]
    fn sec2_2_dev_socket_always_fits() {
        assert!(Instance::dev(&dev_dir(u32::MAX)).socket_path_fits());
        let long = Path::new("/Users").join("u".repeat(90));
        assert!(!Instance::dev(&long).socket_path_fits());
    }

    // Release builds run PROD and debug builds DEV in `$D`, unless `CAFF_INSTANCE_DIR` names a
    // directory; an empty value is unset, and a relative one is made absolute.
    #[test]
    fn sec2_2_selection() {
        assert_eq!(Selection::choose(None, false, 501), Selection::Prod);
        assert_eq!(
            Selection::choose(None, true, 501),
            Selection::Dev(dev_dir(501))
        );
        assert_eq!(
            Selection::choose(Some("".into()), false, 501),
            Selection::Prod
        );
        for debug in [false, true] {
            assert_eq!(
                Selection::choose(Some("/x/d".into()), debug, 501),
                Selection::Dev(PathBuf::from("/x/d"))
            );
        }
        let Selection::Dev(rel) = Selection::choose(Some("d".into()), false, 501) else {
            panic!("a relative directory is DEV");
        };
        assert_eq!(rel, std::env::current_dir().unwrap().join("d"));
        assert_eq!(Selection::Prod.instance(), Instance::prod());
        assert_eq!(
            Selection::Prod.user_paths(Path::new("/Users/someone")),
            UserPaths {
                config: PathBuf::from(
                    "/Users/someone/Library/Application Support/caffeinate2/config.toml"
                ),
                legacy_config: PathBuf::from(
                    "/Users/someone/Library/Application Support/caffeinate2/tray.toml"
                ),
                tray_lock: PathBuf::from(
                    "/Users/someone/Library/Application Support/caffeinate2/tray.lock"
                ),
                sessions: PathBuf::from(
                    "/Users/someone/Library/Application Support/caffeinate2/sessions"
                ),
                login_app: PathBuf::from(
                    "/Users/someone/Library/Application Support/caffeinate2/login-item.json"
                ),
            }
        );
        let dev = Selection::Dev(PathBuf::from("/d"));
        assert_eq!(dev.instance(), Instance::dev(Path::new("/d")));
        assert_eq!(
            dev.user_paths(Path::new("/h")),
            UserPaths::dev(Path::new("/d"))
        );
    }

    // `$D` is made 0700, and an existing one must be this user's alone.
    #[test]
    fn sec2_2_dev_dir_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let d = std::env::temp_dir().join(format!("c2-devdir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        prepare_dev_dir(&d).unwrap();
        let mode = std::fs::metadata(&d).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
        prepare_dev_dir(&d).unwrap();
        std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(prepare_dev_dir(&d).is_err(), "writable by others");
        std::fs::remove_dir(&d).unwrap();
        std::os::unix::fs::symlink("/tmp", &d).unwrap();
        assert!(prepare_dev_dir(&d).is_err(), "a symlink");
        std::fs::remove_file(&d).unwrap();
    }
}
