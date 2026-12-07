//! `-e`, Lid-Closed Mode, through the helper (`caffeinate2_ipc::client`): the instance this run
//! talks to, the hold it asks for (the default limits with the run's overrides; the drop-in reads
//! no settings file, which would link `toml`), its events on the run's kqueue, and the messages.

use std::collections::VecDeque;
use std::ffi::{OsStr, c_int};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use caffeinate2_core::settings::{Floor, LidClosedLimits};
use caffeinate2_ipc::client::{
    self, ClientError, Connection, EndReason, Hold, HoldEvent, HoldOptions, Limit,
};
use caffeinate2_ipc::proto::MAX_DEADLINE;
use caffeinate2_sys::kqueue::{Events, Filter, Kqueue};
use caffeinate2_sys::paths::{self, Instance, Selection};
use caffeinate2_sys::{log, user};

/// The `EVFILT_USER` ident the helper client triggers when it queues an event.
pub const HELPER: usize = 2;
/// The longest utility name in the hold's name, in bytes (the client cuts the name to 64).
const NAME_MAX: usize = 48;

/// Exit status of mode N when the hold ends early (a limit, `pmset`, the helper gone): caff's.
pub const ENDED: c_int = 3;

/// The helper instance of this run: `CAFF_INSTANCE_DIR`'s DEV instance when set, else PROD
/// (release) or the user's DEV directory (debug), as for `caff`.
///
/// # Errors
/// The message when the DEV directory cannot be used.
pub fn instance() -> Result<Instance, String> {
    let selection = Selection::current(user::uid());
    if let Selection::Dev(dir) = &selection {
        paths::prepare_dev_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    Ok(selection.instance())
}

/// The hold's name: `caffeinate2`, with the utility's name or the `-w` pid.
#[must_use]
pub fn hold_name(utility: Option<&OsStr>, wait: i32) -> String {
    match utility {
        Some(argv0) => {
            let base = Path::new(argv0).file_name().unwrap_or(argv0);
            let name = String::from_utf8_lossy(base.as_bytes());
            let mut end = name.len().min(NAME_MAX);
            while !name.is_char_boundary(end) {
                end -= 1;
            }
            format!("caffeinate2: {}", &name[..end])
        }
        None if wait != 0 => format!("caffeinate2: -w {wait}"),
        None => "caffeinate2".to_owned(),
    }
}

/// What the run asks the helper for: the limits, `-t` as the deadline (none past the helper's
/// 365 days: the run's own timer ends it), and the pid held for.
#[must_use]
pub fn hold_options(
    limits: LidClosedLimits,
    timeout: u64,
    on_behalf_of: Option<i32>,
    name: String,
) -> HoldOptions {
    HoldOptions {
        deadline: (timeout != 0 && timeout <= u64::from(MAX_DEADLINE))
            .then(|| Duration::from_secs(timeout)),
        battery_floor: limits.battery_floor.percent_or_zero(),
        thermal: limits.sleep_when_hot,
        resume: limits.resume,
        on_behalf_of,
        name: Some(name),
        program: None,
    }
}

/// The `-v` line for the hold.
#[must_use]
pub fn describe(limits: LidClosedLimits) -> String {
    let floor = match limits.battery_floor {
        Floor::Off => "battery floor off".to_owned(),
        Floor::Percent(p) => format!("battery floor {p}%"),
    };
    let hot = if limits.sleep_when_hot {
        "thermal limit on"
    } else {
        "thermal limit off"
    };
    let resume = if limits.resume { ", resume" } else { "" };
    format!("Lid-Closed Mode ({floor}, {hot}{resume})")
}

/// Why the hold could not start, for stderr.
#[must_use]
pub fn refused(e: &ClientError, floor: u8) -> String {
    let body = match e {
        ClientError::NotInstalled => "Lid-Closed Mode (-e) needs the caffeinate2 helper, which \
                                      is not installed.\ncaffeinate2: install it once with: caff \
                                      helper install"
            .to_owned(),
        ClientError::NotRunning => "the caffeinate2 helper is installed but not running. It may \
                                    be switched off in System Settings > General > Login Items \
                                    & Extensions."
            .to_owned(),
        ClientError::NotAdmin => {
            "Lid-Closed Mode is only available to administrator accounts.".to_owned()
        }
        ClientError::Incompatible { .. } => "the installed helper does not match this \
                                             caffeinate2. Update it with: caff helper install"
            .to_owned(),
        ClientError::Refused { code: 3, .. } => format!(
            "Lid-Closed Mode cannot start: {}.",
            battery_low(floor, "and not charging")
        ),
        ClientError::Refused { code: 4, .. } => {
            "Lid-Closed Mode cannot start: the Mac is too hot.".to_owned()
        }
        ClientError::Refused { code: 8, .. } => "the caffeinate2 helper could not read the sleep \
                                                 setting just now; try again."
            .to_owned(),
        ClientError::Refused { code, name } => no_answer(&format!("ERR {code} {name}")),
        ClientError::Timeout => no_answer("timed out"),
        ClientError::Io(detail) => no_answer(detail),
    };
    format!("caffeinate2: {body}\n")
}

fn no_answer(detail: &str) -> String {
    format!(
        "the caffeinate2 helper did not answer ({detail}). Reinstall it with: caff helper install"
    )
}

fn battery_low(floor: u8, tail: &str) -> String {
    if floor == 0 {
        format!("the battery is low {tail}")
    } else {
        format!("the battery is at or below {floor}% {tail}")
    }
}

/// What one hold event means for the run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reaction {
    /// Nothing to say (`Active`, `Reconnecting`).
    Nothing,
    /// Paused or resumed: this line on stderr; the run goes on.
    Notice(String),
    /// The deadline (`-t`) passed: the hold is over, as the timer says.
    Deadline,
    /// The hold is over early, with this line: a limit, `pmset`, the helper. A `Refused` (only
    /// ever the first event) is this too, with the start error.
    Ended(String),
}

/// Maps one event; `paused` tracks whether the last state was `Paused`, for the resumed line.
#[must_use]
pub fn react(e: HoldEvent, paused: &mut bool, floor: u8) -> Reaction {
    let line = |body: String| format!("caffeinate2: {body}\n");
    match e {
        HoldEvent::Active if std::mem::replace(paused, false) => {
            Reaction::Notice(line("Lid-Closed Mode resumed.".to_owned()))
        }
        HoldEvent::Active | HoldEvent::Reconnecting => Reaction::Nothing,
        HoldEvent::Paused(limit) => {
            *paused = true;
            let why = match limit {
                Limit::Battery => battery_low(floor, "and not charging"),
                Limit::Thermal => "the Mac is too hot".to_owned(),
            };
            Reaction::Notice(line(format!(
                "Lid-Closed Mode paused: {why}. It will resume when that clears."
            )))
        }
        HoldEvent::Ended(EndReason::Deadline) => Reaction::Deadline,
        HoldEvent::Ended(why) => {
            let why = match why {
                EndReason::Battery if floor == 0 => "the battery ran low".to_owned(),
                EndReason::Battery => format!("the battery reached {floor}%"),
                EndReason::Thermal => "the Mac got too hot".to_owned(),
                EndReason::Override => "sleep was turned back on with pmset".to_owned(),
                EndReason::Error(token) => format!("the helper failed ({token})"),
                EndReason::HelperGone | EndReason::Deadline => {
                    "the helper went away and did not come back".to_owned()
                }
            };
            Reaction::Ended(line(format!("Lid-Closed Mode stopped: {why}.")))
        }
        HoldEvent::Refused(e) => Reaction::Ended(refused(&e, floor)),
    }
}

/// How the start of the hold ended.
#[derive(Debug, PartialEq, Eq)]
pub enum Start {
    /// The hold runs (or already passed its deadline: `reached`).
    Held { reached: bool },
    /// The run ended first: the watched process exited or the timer fired.
    RunOver,
}

/// A live hold, its events queued by the client's thread and announced on the run's kqueue.
#[derive(Debug)]
pub struct LidHold {
    hold: Option<Hold>,
    queue: Arc<Mutex<VecDeque<HoldEvent>>>,
    floor: u8,
    paused: bool,
}

impl LidHold {
    /// Connects and asks for the hold; its events trigger [`HELPER`] on `kq`.
    ///
    /// # Errors
    /// The exit status (1) once the reason is on stderr.
    pub fn ask(kq: &Arc<Kqueue>, opts: HoldOptions) -> Result<LidHold, c_int> {
        let floor = opts.battery_floor;
        let fail = |text: String| {
            log::write_stderr(text.as_bytes());
            1
        };
        let inst = instance().map_err(|e| fail(format!("caffeinate2: {e}\n")))?;
        kq.add_user(HELPER)
            .map_err(|e| fail(format!("caffeinate2: {e}\n")))?;
        let conn = Connection::open(&inst, client::GREETING_TIMEOUT)
            .map_err(|e| fail(refused(&e, floor)))?;
        let queue: Arc<Mutex<VecDeque<HoldEvent>>> = Arc::default();
        let (to_kq, to_queue) = (Arc::clone(kq), Arc::clone(&queue));
        let hold = conn
            .acquire(opts, move |e| {
                to_queue
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push_back(e);
                let _ = to_kq.trigger_user(HELPER);
            })
            .map_err(|e| fail(refused(&e, floor)))?;
        Ok(LidHold {
            hold: Some(hold),
            queue,
            floor,
            paused: false,
        })
    }

    /// Waits on `kq` for the hold's first event: a refusal ends the start (its message on
    /// stderr), anything else starts the run. A `Proc` or `Timer` event first means the run is
    /// over already.
    ///
    /// # Errors
    /// The exit status (1) once the reason is on stderr.
    pub fn first(&mut self, kq: &Kqueue) -> Result<Start, c_int> {
        let mut events = Events::with_capacity(4);
        let first = loop {
            if let Some(e) = self.next() {
                break e;
            }
            if let Err(e) = kq.wait(&mut events, None) {
                log::write_stderr(format!("caffeinate2: {e}\n").as_bytes());
                return Err(1);
            }
            if events
                .iter()
                .any(|ev| matches!(ev.filter, Filter::Proc | Filter::Timer))
            {
                self.release();
                return Ok(Start::RunOver);
            }
        };
        match react(first, &mut self.paused, self.floor) {
            Reaction::Nothing => Ok(Start::Held { reached: false }),
            Reaction::Notice(line) => {
                log::write_stderr(line.as_bytes());
                Ok(Start::Held { reached: false })
            }
            Reaction::Deadline => {
                self.release();
                Ok(Start::Held { reached: true })
            }
            Reaction::Ended(line) => {
                log::write_stderr(line.as_bytes());
                self.release();
                Err(1)
            }
        }
    }

    /// The queued events after a [`HELPER`] trigger: notices go to stderr. `Some(reached)` when
    /// the hold is over, `reached` for its deadline (its ending line is then on stderr).
    pub fn events(&mut self) -> Option<bool> {
        while let Some(e) = self.next() {
            if self.hold.is_none() {
                continue;
            }
            match react(e, &mut self.paused, self.floor) {
                Reaction::Nothing => {}
                Reaction::Notice(line) => log::write_stderr(line.as_bytes()),
                Reaction::Deadline => {
                    self.release();
                    return Some(true);
                }
                Reaction::Ended(line) => {
                    log::write_stderr(line.as_bytes());
                    self.release();
                    return Some(false);
                }
            }
        }
        None
    }

    fn next(&self) -> Option<HoldEvent> {
        self.queue
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front()
    }

    /// Releases the hold (dropping it, which closes the connection).
    pub fn release(&mut self) {
        self.hold = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hold_names() {
        assert_eq!(hold_name(None, 0), "caffeinate2");
        assert_eq!(hold_name(None, 42), "caffeinate2: -w 42");
        assert_eq!(
            hold_name(Some("/usr/bin/make".as_ref()), 42),
            "caffeinate2: make"
        );
        let long = format!("{}é", "a".repeat(47));
        assert_eq!(
            hold_name(Some(long.as_ref()), 0),
            format!("caffeinate2: {}", "a".repeat(47))
        );
    }

    #[test]
    fn options_are_the_defaults_with_the_overrides() {
        let opts = hold_options(LidClosedLimits::default(), 0, None, "caffeinate2".into());
        assert_eq!(
            opts,
            HoldOptions {
                name: Some("caffeinate2".into()),
                ..HoldOptions::default()
            }
        );
        let limits = LidClosedLimits {
            battery_floor: Floor::Off,
            sleep_when_hot: false,
            resume: true,
        };
        let opts = hold_options(limits, 600, Some(77), String::new());
        assert_eq!(
            (opts.battery_floor, opts.thermal, opts.resume),
            (0, false, true)
        );
        assert_eq!(opts.deadline, Some(Duration::from_secs(600)));
        assert_eq!(opts.on_behalf_of, Some(77));
        // Past the helper's limit the run's own timer ends it.
        let far = hold_options(limits, u64::from(MAX_DEADLINE) + 1, None, String::new());
        assert_eq!(far.deadline, None);
        assert_eq!(
            describe(limits),
            "Lid-Closed Mode (battery floor off, thermal limit off, resume)"
        );
        assert_eq!(
            describe(LidClosedLimits::default()),
            "Lid-Closed Mode (battery floor 15%, thermal limit on, resume)"
        );
    }

    #[test]
    fn start_errors() {
        assert_eq!(
            refused(&ClientError::NotInstalled, 15),
            "caffeinate2: Lid-Closed Mode (-e) needs the caffeinate2 helper, which is not \
             installed.\ncaffeinate2: install it once with: caff helper install\n"
        );
        assert_eq!(
            refused(
                &ClientError::Refused {
                    code: 3,
                    name: "battery".into()
                },
                15
            ),
            "caffeinate2: Lid-Closed Mode cannot start: the battery is at or below 15% and not \
             charging.\n"
        );
        assert_eq!(
            refused(&ClientError::Timeout, 15),
            "caffeinate2: the caffeinate2 helper did not answer (timed out). Reinstall it with: \
             caff helper install\n"
        );
        for e in [
            ClientError::NotRunning,
            ClientError::NotAdmin,
            ClientError::Incompatible { proto: 9 },
            ClientError::Io("reset".into()),
        ] {
            let text = refused(&e, 15);
            assert!(
                text.starts_with("caffeinate2: ") && text.ends_with('\n'),
                "{text}"
            );
        }
    }

    #[test]
    fn events_during_the_run() {
        let mut paused = false;
        let mut r = |e| react(e, &mut paused, 15);
        assert_eq!(r(HoldEvent::Active), Reaction::Nothing);
        assert_eq!(
            r(HoldEvent::Paused(Limit::Thermal)),
            Reaction::Notice(
                "caffeinate2: Lid-Closed Mode paused: the Mac is too hot. It will resume when \
                 that clears.\n"
                    .into()
            )
        );
        assert_eq!(r(HoldEvent::Reconnecting), Reaction::Nothing);
        assert_eq!(
            r(HoldEvent::Active),
            Reaction::Notice("caffeinate2: Lid-Closed Mode resumed.\n".into())
        );
        assert_eq!(r(HoldEvent::Ended(EndReason::Deadline)), Reaction::Deadline);
        for (why, text) in [
            (EndReason::Battery, "the battery reached 15%"),
            (EndReason::Thermal, "the Mac got too hot"),
            (EndReason::Override, "sleep was turned back on with pmset"),
            (EndReason::Error("x".into()), "the helper failed (x)"),
            (
                EndReason::HelperGone,
                "the helper went away and did not come back",
            ),
        ] {
            assert_eq!(
                r(HoldEvent::Ended(why)),
                Reaction::Ended(format!("caffeinate2: Lid-Closed Mode stopped: {text}.\n"))
            );
        }
        assert_eq!(
            r(HoldEvent::Refused(ClientError::NotAdmin)),
            Reaction::Ended(refused(&ClientError::NotAdmin, 15))
        );
    }
}
