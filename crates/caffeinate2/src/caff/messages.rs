//! The run-mode message catalogue of `caff` (errors, warnings and notes) and its banner.
//! Usage errors, the help and the version are clap's (`super::cli`). Snapshot-tested.

use std::fmt::Write as _;

use super::parse::Kinds;
use caffeinate2_core::duration::When;
use caffeinate2_ipc::proto::PROTO;
use caffeinate2_sys::kind;

/// When `getpwuid_r` finds no home, so there is no settings file or DEV instance.
pub const NO_HOME: &str = "caff: this user has no home directory\n";

/// Why Lid-Closed Mode cannot start, paused or stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Limit {
    /// The battery limit; `percent` is the charge caff read, when it could.
    Battery { percent: Option<u8>, floor: u8 },
    /// The heat rule.
    Hot,
}

/// One line (or two) of the catalogue, with its values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Msg {
    /// `-w` names no process.
    NoProcess(i32),
    /// An assertion failed: the IOKit type, and the `IOReturn` when there is one.
    AssertionFailed {
        kind: &'static str,
        code: Option<libcaff::IoReturn>,
    },
    /// The command cannot run: the command as typed and `strerror`'s text.
    CannotRun {
        cmd: String,
        error: String,
    },
    /// The command was not found, with a hint about durations when its name starts with a digit.
    NotFound {
        cmd: String,
    },
    NotInstalled,
    NotRunning,
    NotAdmin,
    /// The helper did not answer, and why.
    NoAnswer(String),
    /// The installed helper's protocol (its greeting's, 0 when it is not ours) or instance does
    /// not match this `caff`.
    Mismatch(u32),
    /// The helper could not read the sleep setting just now.
    Unavailable,
    /// The helper runs, but this macOS cannot write the sleep setting (refusal 11).
    Unsupported,
    CannotStart(Limit),
    NeedsMacos15,
    /// Lid-closed mode stopped at a limit.
    Stopped(Limit),
    /// Sleep was turned back on with `pmset`.
    Override,
    /// The helper went away and did not come back.
    HelperGone,
    /// A bad settings value, replaced by its default.
    BadValue {
        path: String,
        key: String,
        error: String,
    },
    /// The helper failed, with its error token.
    HelperFailed(String),
    /// An unreadable settings file: the default lid-closed limits apply.
    BadFile {
        path: String,
        error: String,
    },
    /// The time limit is reached while the command, named here, still runs.
    TimeUp(String),
    /// The installed helper is from a different build.
    Stale,
    Paused(Limit),
    Resumed,
}

impl Msg {
    /// The bytes for stderr, each line ending in `\n`.
    #[must_use]
    pub fn text(&self) -> String {
        format!("caff: {}\n", self.body())
    }

    fn body(&self) -> String {
        match self {
            Msg::NoProcess(pid) => format!("no process with ID {pid}"),
            Msg::AssertionFailed { kind, code } => {
                let code = match *code {
                    Some(c) => format!("{} 0x{:08x}", c.name(), c.bits()),
                    None => "no IOReturn".to_owned(),
                };
                format!("could not prevent sleep: {kind} assertion failed ({code})")
            }
            Msg::CannotRun { cmd, error } => format!("{cmd}: {error}"),
            Msg::NotFound { cmd } => {
                let mut s = format!("{cmd}: command not found");
                if cmd.starts_with(|c: char| c.is_ascii_digit()) {
                    let _ = write!(
                        s,
                        "\ncaff: if '{cmd}' was meant as a duration, durations look like 90, 10m \
                         or 1h30m"
                    );
                }
                s
            }
            Msg::NotInstalled => "Lid-Closed Mode (-e) needs the caffeinate2 helper, which is not \
                                  installed.\ncaff: install it once with: caff helper install"
                .to_owned(),
            Msg::NotRunning => "the caffeinate2 helper is installed but not running. It may be \
                                switched off in System Settings > General > Login Items & \
                                Extensions."
                .to_owned(),
            Msg::NotAdmin => "Lid-Closed Mode is only available to administrator accounts.".into(),
            Msg::NoAnswer(detail) => format!(
                "the caffeinate2 helper did not answer ({detail}). Reinstall it with: caff \
                 helper install"
            ),
            Msg::Mismatch(proto) if *proto != 0 && *proto != PROTO => format!(
                "the installed helper speaks protocol {proto}, but this caff needs protocol \
                 {PROTO}. Update it with: caff helper install"
            ),
            Msg::Mismatch(_) => "the installed helper does not match this caff. Update it with: \
                                 caff helper install"
                .to_owned(),
            Msg::Unavailable => "the caffeinate2 helper could not read the sleep setting just \
                                 now; try again."
                .to_owned(),
            Msg::Unsupported => "Lid-Closed Mode is not available: this version of macOS \
                                 doesn't let the caffeinate2 helper turn sleep off. Remove the \
                                 helper with: caff helper uninstall"
                .to_owned(),
            Msg::CannotStart(limit) => format!("Lid-Closed Mode cannot start: {}.", start(*limit)),
            Msg::NeedsMacos15 => "needs macOS 15 or later".to_owned(),
            Msg::Stopped(limit) => format!("Lid-Closed Mode stopped: {}.", stopped(*limit)),
            Msg::Override => {
                "Lid-Closed Mode stopped: sleep was turned back on with pmset.".to_owned()
            }
            Msg::HelperGone => {
                "Lid-Closed Mode stopped: the helper went away and did not come back.".to_owned()
            }
            Msg::BadValue { path, key, error } => {
                format!("{path}: {key}: {error}; using the default.")
            }
            Msg::HelperFailed(token) => {
                format!("Lid-Closed Mode stopped: the helper failed ({token}).")
            }
            Msg::BadFile { path, error } => {
                format!("{path}: {error}; using the default Lid-Closed Mode limits.")
            }
            Msg::TimeUp(cmd) => format!(
                "time limit reached; no longer keeping the Mac awake ({cmd} is still running)."
            ),
            Msg::Stale => "note: the installed helper is from a different build. Update it \
                           with: caff helper install"
                .to_owned(),
            Msg::Paused(limit) => format!(
                "Lid-Closed Mode paused: {}. It will resume when that clears.",
                start(*limit)
            ),
            Msg::Resumed => "Lid-Closed Mode resumed.".to_owned(),
        }
    }
}

/// The reason in the cannot-start and paused lines. With the floor off no battery limit trips, so
/// a battery refusal then has no percentage to show; neither has an unreadable battery.
fn start(limit: Limit) -> String {
    match limit {
        Limit::Battery {
            percent: Some(p),
            floor: f @ 1..,
        } => format!("the battery is at {p}% (limit {f}%) and not charging"),
        Limit::Battery { floor: f @ 1.., .. } => {
            format!("the battery is at or below {f}% and not charging")
        }
        Limit::Battery { .. } => "the battery is low and not charging".to_owned(),
        Limit::Hot => "the Mac is too hot".to_owned(),
    }
}

/// The reason in the stopped line.
fn stopped(limit: Limit) -> String {
    match limit {
        Limit::Battery { floor: f @ 1.., .. } => format!("the battery reached {f}%"),
        Limit::Battery { .. } => "the battery ran low".to_owned(),
        Limit::Hot => "the Mac got too hot".to_owned(),
    }
}

/// The tty banner of mode N: `caff: keeping this Mac awake{kinds}{limit}. Press
/// Ctrl-C to stop.`
#[must_use]
pub fn banner(kinds: Kinds, when: Option<When>, wait: Option<i32>) -> String {
    let extras: Vec<&str> = kind::CAFF_ORDER
        .into_iter()
        .filter_map(|k| kind::info(k).banner.filter(|_| kinds.get(k)))
        .chain(kinds.lid_closed.then_some("Lid-Closed Mode"))
        .collect();
    let kinds = if extras.is_empty() {
        String::new()
    } else {
        format!(" ({})", extras.join(", "))
    };
    let limit = match (wait, when) {
        (None, None) => String::new(),
        (None, Some(w @ When::Duration(_))) => format!(" for {w}"),
        (None, Some(w @ When::Deadline(_))) => format!(" {w}"),
        (Some(pid), when) => format!(" until process {pid} exits{}", at_most(when)),
    };
    format!("caff: keeping this Mac awake{kinds}{limit}. Press Ctrl-C to stop.\n")
}

/// `, for at most 2h` / `, until 17:30` after a command or a `-w` pid.
#[must_use]
pub fn at_most(when: Option<When>) -> String {
    match when {
        None => String::new(),
        Some(w @ When::Duration(_)) => format!(", for at most {w}"),
        Some(w @ When::Deadline(_)) => format!(", {w}"),
    }
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;

    use super::{Limit, Msg, banner};
    use crate::caff::parse::Kinds;
    use caffeinate2_core::duration::{Clock, When};
    use caffeinate2_ipc::proto::PROTO;

    fn golden(name: &str) -> String {
        let path = format!(
            "{}/tests/golden/caff_text/{name}",
            env!("CARGO_MANIFEST_DIR")
        );
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"))
    }

    /// Every catalogue entry this file renders, with sample values, in the catalogue's order.
    /// `messages.txt` is the catalogue text with those values filled in; a changed message is a
    /// deliberate diff there.
    fn all() -> Vec<(&'static str, Msg)> {
        let battery = Limit::Battery {
            percent: Some(14),
            floor: 15,
        };
        vec![
            ("E-110", Msg::NoProcess(4242)),
            (
                "E-111",
                Msg::AssertionFailed {
                    kind: "PreventUserIdleSystemSleep",
                    code: Some(libcaff::IoReturn::NOT_PRIVILEGED),
                },
            ),
            (
                "E-126",
                Msg::CannotRun {
                    cmd: "/etc/hosts".into(),
                    error: "Permission denied".into(),
                },
            ),
            ("E-127", Msg::NotFound { cmd: "mkae".into() }),
            (
                "E-127b",
                Msg::NotFound {
                    cmd: "1hr30".into(),
                },
            ),
            ("E-130", Msg::NotInstalled),
            ("E-131", Msg::NotRunning),
            ("E-132", Msg::NotAdmin),
            ("E-133", Msg::NoAnswer("timed out".into())),
            ("E-134", Msg::Mismatch(0)),
            ("E-134", Msg::Mismatch(PROTO - 1)),
            ("E-136", Msg::Unavailable),
            ("E-137", Msg::Unsupported),
            ("E-140", Msg::CannotStart(battery)),
            ("E-140", Msg::CannotStart(Limit::Hot)),
            ("E-160", Msg::NeedsMacos15),
            ("W-01", Msg::Stopped(battery)),
            ("W-01", Msg::Stopped(Limit::Hot)),
            ("W-02", Msg::Override),
            ("W-03", Msg::HelperGone),
            (
                "W-04",
                Msg::BadValue {
                    path: "/x/config.toml".into(),
                    key: "lid_closed.battery_floor".into(),
                    error: "expected 1 to 100 or \"off\"".into(),
                },
            ),
            ("W-05", Msg::HelperFailed("set-failed".into())),
            (
                "W-06",
                Msg::BadFile {
                    path: "/x/config.toml".into(),
                    error: "line 3: invalid key".into(),
                },
            ),
            ("N-01", Msg::TimeUp("make".into())),
            ("N-02", Msg::Stale),
            ("N-03", Msg::Paused(battery)),
            ("N-03", Msg::Paused(Limit::Hot)),
            ("N-04", Msg::Resumed),
        ]
    }

    #[test]
    fn catalogue_matches_the_golden_file() {
        let mut got = String::new();
        for (id, msg) in all() {
            let _ = write!(got, "[{id}]\n{}", msg.text());
        }
        assert_eq!(got, golden("messages.txt"));
    }

    #[test]
    fn help_and_version_match_the_golden_files() {
        use clap::CommandFactory;
        let mut cmd = crate::caff::cli::Cli::command();
        let help = cmd.render_help().to_string();
        assert_eq!(help, golden("help.txt"));
        assert_eq!(
            format!("{}\n", cmd.render_version().trim_end()),
            format!("caff {}\n", env!("CARGO_PKG_VERSION"))
        );
    }

    #[test]
    fn e_140_with_an_off_floor_or_unknown_charge_shows_no_wrong_number() {
        let off = Msg::CannotStart(Limit::Battery {
            percent: Some(3),
            floor: 0,
        });
        assert_eq!(
            off.text(),
            "caff: Lid-Closed Mode cannot start: the battery is low and not charging.\n"
        );
        let unread = Msg::Paused(Limit::Battery {
            percent: None,
            floor: 20,
        });
        assert!(
            unread.text().contains("at or below 20%"),
            "{}",
            unread.text()
        );
        let w01 = Msg::Stopped(Limit::Battery {
            percent: None,
            floor: 0,
        });
        assert!(!w01.text().contains('%'), "{}", w01.text());
    }

    #[test]
    fn e_111_without_a_known_name() {
        let m = Msg::AssertionFailed {
            kind: "UserIsActive",
            code: Some(libcaff::IoReturn::new(0x1234)),
        };
        assert_eq!(
            m.text(),
            "caff: could not prevent sleep: UserIsActive assertion failed (IOReturn 0x00001234)\n"
        );
    }

    #[test]
    fn banners() {
        let k = Kinds::default();
        let d = |s| Some(When::Duration(s));
        let at = Some(When::Deadline(Clock {
            hour: 17,
            minute: 30,
        }));
        let tail = ". Press Ctrl-C to stop.\n";
        let cases = [
            (k, None, None, "caff: keeping this Mac awake"),
            (k, d(5400), None, "caff: keeping this Mac awake for 1h30m"),
            (k, at, None, "caff: keeping this Mac awake until 17:30"),
            (
                k,
                None,
                Some(4242),
                "caff: keeping this Mac awake until process 4242 exits",
            ),
            (
                k,
                d(7200),
                Some(4242),
                "caff: keeping this Mac awake until process 4242 exits, for at most 2h",
            ),
            (
                Kinds { display: true, ..k },
                None,
                None,
                "caff: keeping this Mac awake (display on)",
            ),
            (
                Kinds {
                    lid_closed: true,
                    ..k
                },
                d(28_800),
                None,
                "caff: keeping this Mac awake (Lid-Closed Mode) for 8h",
            ),
            (
                Kinds {
                    idle: true,
                    display: true,
                    lid_closed: true,
                    ..k
                },
                None,
                None,
                "caff: keeping this Mac awake (display on, Lid-Closed Mode)",
            ),
        ];
        for (kinds, when, wait, want) in cases {
            assert_eq!(banner(kinds, when, wait), format!("{want}{tail}"));
        }
    }
}
