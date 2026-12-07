//! `caff -e` (Lid-Closed Mode): reading the `[lid_closed]` limits through `caffeinate2_core::settings`, the
//! helper hold through `caffeinate2_ipc::client`, and the mapping of client results and events to
//! messages and exit codes.

use std::path::Path;
use std::time::Duration;

use super::messages::{self, Msg};
use caffeinate2_core::settings::{self, ConfigRead, LidClosedLimits, Syntax};
use caffeinate2_ipc::client::{ClientError, EndReason, HoldEvent, HoldOptions, Limit};
use caffeinate2_sys::paths::{Instance, InstanceKind};
use caffeinate2_sys::system;

/// The `[lid_closed]` limits of the settings file at `path`, with a warning for each bad value and
/// one for a file that cannot be used: a missing file, table or key is the default.
#[must_use]
pub fn limits(path: &Path) -> (LidClosedLimits, Vec<Msg>) {
    limits_from(&path.display().to_string(), settings::read(path))
}

/// [`limits`] over a read already made.
#[must_use]
pub fn limits_from(path: &str, read: Result<ConfigRead, Syntax>) -> (LidClosedLimits, Vec<Msg>) {
    match read {
        Ok(read) => {
            let warnings = read
                .warnings
                .into_iter()
                .filter(|w| w.key == "lid_closed" || w.key.starts_with("lid_closed."))
                .map(|w| Msg::BadValue {
                    path: path.to_owned(),
                    key: w.key,
                    error: w.error,
                })
                .collect();
            (read.config.lid_closed, warnings)
        }
        Err(syntax) => {
            let error = match syntax.line {
                Some(line) => format!("line {line}: {}", syntax.msg),
                None => syntax.msg,
            };
            let w06 = Msg::BadFile {
                path: path.to_owned(),
                error,
            };
            (LidClosedLimits::default(), vec![w06])
        }
    }
}

/// The hold caff asks for: the limits copied field by field,
/// `deadline` = what is left of `WHEN`, `on_behalf_of` only for `-w` (a command's pid is sent by
/// an update once it is spawned).
#[must_use]
pub fn hold_options(
    limits: LidClosedLimits,
    deadline: Option<Duration>,
    wait: Option<i32>,
    name: String,
) -> HoldOptions {
    HoldOptions {
        deadline,
        battery_floor: limits.battery_floor.percent_or_zero(),
        thermal: limits.sleep_when_hot,
        resume: limits.resume,
        on_behalf_of: wait,
        name: Some(name),
        program: None,
    }
}

/// The battery charge for a battery reason: the DEV helper's fake power when it has one (so
/// caff reports what the helper judged), else the real read.
#[must_use]
pub fn battery_percent(inst: &Instance) -> Option<u8> {
    let power = match &inst.kind {
        InstanceKind::Dev { fakes } => system::dev_power(fakes),
        InstanceKind::Prod { .. } => system::power().map_err(system::Fault::from),
    };
    power.ok()?.battery_percent
}

/// A limit as the messages show it.
pub fn limit(l: Limit, floor: u8, percent: impl FnOnce() -> Option<u8>) -> messages::Limit {
    match l {
        Limit::Battery => messages::Limit::Battery {
            percent: percent(),
            floor,
        },
        Limit::Thermal => messages::Limit::Hot,
    }
}

/// The message for a hold that could not be taken at start (all exit 1).
pub fn refused(e: &ClientError, floor: u8, percent: impl FnOnce() -> Option<u8>) -> Msg {
    match e {
        ClientError::NotInstalled => Msg::NotInstalled,
        ClientError::NotRunning => Msg::NotRunning,
        ClientError::NotAdmin => Msg::NotAdmin,
        ClientError::Incompatible { proto } => Msg::Mismatch(*proto),
        ClientError::Refused { code: 3, .. } => {
            Msg::CannotStart(limit(Limit::Battery, floor, percent))
        }
        ClientError::Refused { code: 4, .. } => Msg::CannotStart(messages::Limit::Hot),
        ClientError::Refused { code: 8, .. } => Msg::Unavailable,
        ClientError::Refused { code: 11, .. } => Msg::Unsupported,
        ClientError::Refused { code, name } => Msg::NoAnswer(format!("ERR {code} {name}")),
        ClientError::Timeout => Msg::NoAnswer("timed out".to_owned()),
        ClientError::Io(detail) => Msg::NoAnswer(detail.clone()),
    }
}

/// What a hold event means for the run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reaction {
    /// Nothing to do (`Reconnecting`, a first `Active`).
    Nothing,
    /// A paused or resumed notice; the run goes on.
    Notice(Msg),
    /// `Ended(Deadline)`: as if `WHEN` was reached.
    Deadline,
    /// Any other `Ended`: the hold is over, with a warning; mode N exits 3, a command keeps
    /// running.
    Ended(Msg),
    /// `Refused`, which only ever comes first: the run never starts (exit 1, the message of
    /// [`refused`]).
    Refused(Msg),
}

/// Maps one event; `paused` tracks whether the last state was `Paused`, for the resumed notice.
pub fn react(
    e: HoldEvent,
    paused: &mut bool,
    floor: u8,
    percent: impl FnOnce() -> Option<u8>,
) -> Reaction {
    match e {
        HoldEvent::Active if std::mem::replace(paused, false) => Reaction::Notice(Msg::Resumed),
        HoldEvent::Active | HoldEvent::Reconnecting => Reaction::Nothing,
        HoldEvent::Paused(l) => {
            *paused = true;
            Reaction::Notice(Msg::Paused(limit(l, floor, percent)))
        }
        HoldEvent::Ended(EndReason::Deadline) => Reaction::Deadline,
        HoldEvent::Ended(EndReason::Battery) => {
            Reaction::Ended(Msg::Stopped(limit(Limit::Battery, floor, || None)))
        }
        HoldEvent::Ended(EndReason::Thermal) => Reaction::Ended(Msg::Stopped(messages::Limit::Hot)),
        HoldEvent::Ended(EndReason::Override) => Reaction::Ended(Msg::Override),
        HoldEvent::Ended(EndReason::Error(token)) => Reaction::Ended(Msg::HelperFailed(token)),
        HoldEvent::Ended(EndReason::HelperGone) => Reaction::Ended(Msg::HelperGone),
        HoldEvent::Refused(e) => Reaction::Refused(refused(&e, floor, percent)),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{Reaction, hold_options, limits_from, react, refused};
    use crate::caff::messages::{Limit as Shown, Msg};
    use caffeinate2_core::settings::{self, Floor, LidClosedLimits};
    use caffeinate2_ipc::client::{ClientError, EndReason, HoldEvent, HoldOptions, Limit};

    fn read(text: &str) -> (LidClosedLimits, Vec<String>) {
        let (e, msgs) = limits_from("/x/config.toml", settings::parse(text));
        (e, msgs.iter().map(Msg::text).collect())
    }

    #[test]
    fn missing_table_is_the_hold_defaults() {
        let (e, w) = read("");
        assert_eq!(w, Vec::<String>::new());
        let opts = hold_options(e, None, None, "caff".into());
        assert_eq!(
            opts,
            HoldOptions {
                name: Some("caff".into()),
                ..HoldOptions::default()
            }
        );
    }

    #[test]
    fn floor_heat_and_resume_are_copied() {
        let (e, w) =
            read("[lid_closed]\nbattery_floor = 30\nsleep_when_hot = false\nresume = true\n");
        assert_eq!(w, Vec::<String>::new());
        let opts = hold_options(
            e,
            Some(Duration::from_secs(60)),
            Some(4242),
            "caff: -w 4242".into(),
        );
        assert_eq!(
            (opts.battery_floor, opts.thermal, opts.resume),
            (30, false, true)
        );
        assert_eq!(opts.deadline, Some(Duration::from_secs(60)));
        assert_eq!(opts.on_behalf_of, Some(4242));
        let (off, _) = read("[lid_closed]\nbattery_floor = \"off\"\n");
        assert_eq!(off.battery_floor, Floor::Off);
        assert_eq!(
            hold_options(off, None, None, String::new()).battery_floor,
            0
        );
    }

    #[test]
    fn w_04_bad_value_keeps_that_keys_default() {
        let (e, w) = read("[lid_closed]\nbattery_floor = 300\nresume = true\n");
        assert_eq!(e.battery_floor, Floor::Percent(15));
        assert!(e.resume);
        assert_eq!(w.len(), 1, "{w:?}");
        assert!(
            w[0].starts_with("caff: /x/config.toml: lid_closed.battery_floor: ")
                && w[0].ends_with("; using the default.\n"),
            "{w:?}"
        );
        // A bad value elsewhere in the file is the menu bar's business, not caff's.
        let (_, w) = read("[options]\nscreen_on = 3\n");
        assert_eq!(w, Vec::<String>::new());
    }

    #[test]
    fn w_06_syntax_error_is_all_defaults() {
        let (e, w) = read("[lid_closed]\nbattery_floor = 30\nresume = \n");
        assert_eq!(e, LidClosedLimits::default());
        assert_eq!(w.len(), 1);
        assert!(
            w[0].starts_with("caff: /x/config.toml: line 3: ")
                && w[0].ends_with("; using the default Lid-Closed Mode limits.\n"),
            "{w:?}"
        );
    }

    #[test]
    fn start_errors_map_to_the_catalogue() {
        let none = || None;
        let cases = [
            (ClientError::NotInstalled, Msg::NotInstalled),
            (ClientError::NotRunning, Msg::NotRunning),
            (ClientError::NotAdmin, Msg::NotAdmin),
            (ClientError::Incompatible { proto: 2 }, Msg::Mismatch(2)),
            (
                ClientError::Refused {
                    code: 8,
                    name: "unavailable".into(),
                },
                Msg::Unavailable,
            ),
            (
                ClientError::Refused {
                    code: 11,
                    name: "unsupported".into(),
                },
                Msg::Unsupported,
            ),
            (
                ClientError::Refused {
                    code: 4,
                    name: "thermal".into(),
                },
                Msg::CannotStart(Shown::Hot),
            ),
            (
                ClientError::Refused {
                    code: 2,
                    name: "busy".into(),
                },
                Msg::NoAnswer("ERR 2 busy".into()),
            ),
            (ClientError::Timeout, Msg::NoAnswer("timed out".into())),
            (
                ClientError::Io("reset".into()),
                Msg::NoAnswer("reset".into()),
            ),
        ];
        for (e, want) in cases {
            assert_eq!(refused(&e, 15, none), want, "{e:?}");
        }
        let battery = ClientError::Refused {
            code: 3,
            name: "battery".into(),
        };
        assert_eq!(
            refused(&battery, 15, || Some(14)).text(),
            "caff: Lid-Closed Mode cannot start: the battery is at 14% (limit 15%) and not \
             charging.\n"
        );
    }

    #[test]
    fn events_during_the_run() {
        let mut paused = false;
        let mut r = |e| react(e, &mut paused, 15, || Some(14));
        assert_eq!(r(HoldEvent::Active), Reaction::Nothing);
        assert_eq!(
            r(HoldEvent::Paused(Limit::Battery)),
            Reaction::Notice(Msg::Paused(Shown::Battery {
                percent: Some(14),
                floor: 15
            }))
        );
        assert_eq!(r(HoldEvent::Reconnecting), Reaction::Nothing);
        assert_eq!(r(HoldEvent::Active), Reaction::Notice(Msg::Resumed));
        assert_eq!(r(HoldEvent::Active), Reaction::Nothing);
        assert_eq!(r(HoldEvent::Ended(EndReason::Deadline)), Reaction::Deadline);
        let ended = [
            (EndReason::Battery, "the battery reached 15%"),
            (EndReason::Thermal, "the Mac got too hot"),
            (EndReason::Override, "sleep was turned back on with pmset"),
            (
                EndReason::Error("set-failed".into()),
                "the helper failed (set-failed)",
            ),
            (EndReason::HelperGone, "the helper went away"),
        ];
        for (why, text) in ended {
            let Reaction::Ended(m) = r(HoldEvent::Ended(why)) else {
                panic!()
            };
            assert!(m.text().starts_with("caff: Lid-Closed Mode stopped: "));
            assert!(m.text().contains(text), "{}", m.text());
        }
        // A refusal of the first `Acquire` is the start error it always was.
        let battery = ClientError::Refused {
            code: 3,
            name: "battery".into(),
        };
        assert_eq!(
            r(HoldEvent::Refused(battery.clone())),
            Reaction::Refused(refused(&battery, 15, || Some(14)))
        );
        assert_eq!(
            r(HoldEvent::Refused(ClientError::Timeout)),
            Reaction::Refused(Msg::NoAnswer("timed out".into()))
        );
    }
}
