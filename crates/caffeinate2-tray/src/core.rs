//! `caffeinate2_tray::core`, the pure reducer: `Model`, `Event`, `Effect`, `update`, `reconcile`,
//! `view` and `View`, with the desired-hold rule, transition tables, watcher, ignore rules, modes,
//! menu contents, timing constants and strings. No AppKit, IOKit, threads, clocks or filesystem;
//! its tests are the reducer tables, the property tests and the `insta` view snapshots.
//!
//! Everything arrives as an [`Event`] with the shell's clocks in [`Now`], and leaves as an
//! [`Effect`]. Handlers change the model; [`update`] then always runs `reconcile`, which issues
//! `SetLocal`, `HoldOpen` and `HoldClose` to match the desired holds. Only two handlers issue them
//! directly: a hold whose own event ended it gets its `HoldClose`, and `quit` closes every hold and
//! clears `SetLocal` before `Exit`.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Add;
use std::path::PathBuf;
use std::time::Duration;

use libcaff::Kind;

use caffeinate2_core::attribution::{self, Attribution, ProgramKey};
use caffeinate2_core::duration::{self, When};
use caffeinate2_core::sessions::Record;
use caffeinate2_core::settings::{
    self, Config, ConfigEdit, ConfigRead, Floor, IgnoreRule, LidClosedLimits, Opt, SaveError,
    Syntax, Until, ValueWarning,
};
use caffeinate2_core::watch::Policy;
use caffeinate2_ipc::client::{ClientError, EndReason, HoldEvent, HoldOptions, InstallError};
pub use caffeinate2_ipc::client::{Limit, Verdict};
use caffeinate2_sys::system::ThermalLevel;
use jiff::tz::TimeZone;

mod about;
mod custom;
mod others;
mod strings;
mod view;

#[cfg(test)]
mod tests;

pub use self::about::{REPOSITORY, about_title, diagnostics};
pub use self::custom::{
    Ask, CustomParse, Preview, ask_label, custom_button, custom_command, custom_placeholder,
    custom_preview, floor_button, floor_placeholder, floor_preview, parse_custom, parse_floor,
};
pub use self::others::{Other, others};
pub use self::strings::CUSTOM_LABEL;
pub use self::view::{
    Badge, Button, Check, Icon, Image, Item, ItemId, KeyEquiv, PROGRAM_ROWS, View, button, view,
};

/// How close to a session's deadline a helper's deadline ending counts as the session's end.
pub const POLL: Duration = Duration::from_secs(2);
/// While App Watcher is on, the longest the tray goes without a poll, in case an assertion change
/// was not announced. With the watcher off and the menu closed nothing polls on a timer.
pub const SAFETY_NET: Duration = Duration::from_secs(30);
/// While the menu is open, the longest it goes without a poll and a redraw.
pub const MENU_REFRESH: Duration = Duration::from_secs(5);
/// How late after a computed moment the timer fires, so the moment has passed when it does.
const WAKE_MARGIN: Duration = Duration::from_millis(5);
/// A quiet program's release, and the end of "This Time", on the awake clock.
pub const GRACE: Duration = Duration::from_secs(10);
/// The wait after a failed helper open, between helper probes while not usable, and after a
/// failed local assertion: three separate timers.
pub const RETRY: Duration = Duration::from_secs(10);
/// Each error kind is logged at most once in this much awake time.
pub const ERROR_LOG_INTERVAL: Duration = Duration::from_secs(60);
/// What About opens.
/// System Settings › General › Login Items & Extensions, where a helper switched off is turned
/// back on.
pub const LOGIN_ITEMS_URL: &str =
    "x-apple.systempreferences:com.apple.LoginItems-Settings.extension";
/// The fixed Keep Awake For presets, with their row titles.
pub const PRESETS: [(Duration, &str); 6] = [
    (Duration::from_mins(15), strings::PRESET_15M),
    (Duration::from_mins(30), strings::PRESET_30M),
    (Duration::from_hours(1), strings::PRESET_1H),
    (Duration::from_hours(2), strings::PRESET_2H),
    (Duration::from_hours(4), strings::PRESET_4H),
    (Duration::from_hours(8), strings::PRESET_8H),
];
/// The timed ignore choices of a program row.
pub const IGNORE_FOR: [(Duration, &str); 2] = [
    (Duration::from_hours(1), strings::FOR_1H),
    (Duration::from_hours(8), strings::FOR_8H),
];

/// The kinds that make a program watched.
pub use caffeinate2_core::watch::QUALIFYING;

pub type KindSet = BTreeSet<Kind>;

/// Wall-clock time (`CLOCK_REALTIME`) since the Unix epoch.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Timestamp(pub Duration);

impl Timestamp {
    /// Whole Unix seconds; a negative count is the epoch.
    #[must_use]
    pub fn from_unix_secs(secs: i64) -> Timestamp {
        Timestamp(Duration::from_secs(u64::try_from(secs).unwrap_or(0)))
    }

    /// Unix seconds, rounded down.
    #[must_use]
    pub fn unix_secs(self) -> i64 {
        i64::try_from(self.0.as_secs()).unwrap_or(i64::MAX)
    }
}

impl Add<Duration> for Timestamp {
    type Output = Timestamp;
    fn add(self, d: Duration) -> Timestamp {
        Timestamp(self.0.saturating_add(d))
    }
}

/// The shell's clocks at the event. Times of day are formatted in [`Model::zone`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Now {
    /// `CLOCK_UPTIME_RAW`: stops while asleep.
    pub awake: Duration,
    /// `CLOCK_MONOTONIC_RAW`: counts sleep.
    pub cont: Duration,
    pub wall: Timestamp,
}

/// The whole state of the menu bar app.
#[derive(Debug, Clone)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "independent flags of the menu bar app's state"
)]
pub struct Model {
    /// The last good parse plus in-memory edits.
    pub config: Config,
    pub config_problem: Option<ConfigProblem>,
    /// True iff the last read of the file was a syntax error.
    pub writes_blocked: bool,
    pub session: Option<Session>,
    pub programs: BTreeMap<ProgramKey, Program>,
    /// "This Time" ignores; memory only.
    pub this_time: BTreeSet<ProgramKey>,
    /// `None` until the first probe answers.
    pub verdict: Option<Verdict>,
    /// How many holds the helper had at the last probe that reached it, everyone's; `None` when
    /// it could not be asked.
    pub helper_holds: Option<usize>,
    /// Awake time of the last probe asked for.
    pub probed_at: Option<Duration>,
    pub holds: BTreeMap<HoldKey, Hold>,
    /// Latch: no hold opens while set.
    pub stopped: Option<StopReason>,
    /// Awake; the next helper open allowed after a failed one.
    pub hold_retry_at: Option<Duration>,
    /// Awake; the next tick probe allowed while the helper is not usable. Separate from
    /// `hold_retry_at`, so a probe never delays an open.
    pub probe_at: Option<Duration>,
    /// The tray's own IOKit assertions.
    pub local: Local,
    pub sys: System,
    /// At most one per [`ErrorKind`], newest first.
    pub errors: Vec<UiError>,
    pub login_item: bool,
    /// Debug builds hide Start at Login.
    pub show_login_item: bool,
    pub installing: bool,
    /// Uninstall Helper… is running.
    pub uninstalling: bool,
    /// The settings file, for Open Settings File.
    pub settings_path: PathBuf,
    /// Set by `Quit`: nothing is wanted any more.
    pub quitting: bool,
    /// The local zone every `{time}` is shown in, as the shell read it at start.
    pub zone: TimeZone,
    /// The user's locale shows times on the 12-hour clock (`5:30 PM`), as read at start.
    pub clock12: bool,
    /// Awake time each error kind was last logged.
    pub error_logged: BTreeMap<ErrorKind, Duration>,
    /// The menu is open: it is redrawn on every change and refreshed on a timer.
    pub menu_open: bool,
    /// Awake time of the last poll asked for.
    pub last_poll: Option<Duration>,
    /// `caff`'s keep-awakes outside the tray, as read when the menu last opened.
    pub others: Vec<Other>,
    /// With App Watcher off, the programs keeping the Mac awake at the last poll while the menu
    /// was open; cleared when it closes.
    pub preventing: Vec<Preventer>,
}

impl Default for Model {
    fn default() -> Model {
        Model {
            config: Config::default(),
            config_problem: None,
            writes_blocked: false,
            session: None,
            programs: BTreeMap::new(),
            this_time: BTreeSet::new(),
            verdict: None,
            helper_holds: None,
            others: Vec::new(),
            preventing: Vec::new(),
            probed_at: None,
            holds: BTreeMap::new(),
            stopped: None,
            hold_retry_at: None,
            probe_at: None,
            local: Local::default(),
            sys: System::default(),
            errors: Vec::new(),
            login_item: false,
            show_login_item: true,
            installing: false,
            uninstalling: false,
            settings_path: PathBuf::new(),
            quitting: false,
            zone: TimeZone::UTC,
            clock12: false,
            error_logged: BTreeMap::new(),
            menu_open: false,
            last_poll: None,
        }
    }
}

/// What is wrong with the settings file. Value warnings and unknown keys can occur in the same
/// file, and both show, so a file that parsed carries both lists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigProblem {
    /// The file does not parse: writes are blocked.
    Syntax(Syntax),
    /// The file parsed with bad values or unknown keys; at least one list is non-empty.
    Values {
        warnings: Vec<ValueWarning>,
        unknown_keys: Vec<String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Session {
    pub started_wall: Timestamp,
    pub deadline: Option<Deadline>,
}

/// Fixed when the session starts or its time changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Deadline {
    pub cont: Duration,
    pub wall: Timestamp,
}

/// One program the watcher lists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Program {
    pub key: ProgramKey,
    pub name: String,
    /// Apps only; the shell draws its icon.
    pub bundle_path: Option<PathBuf>,
    /// The qualifying kinds seen in the last poll that saw it.
    pub kinds: KindSet,
    /// Subject pids.
    pub pids: BTreeSet<i32>,
    /// `cont`, for "· 25 min".
    pub episode_start: Duration,
    /// Awake.
    pub last_seen: Duration,
    /// False: releasing, grace running.
    pub seen_last_poll: bool,
}

/// A program keeping the Mac awake while App Watcher is off: listed, never held.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Preventer {
    pub key: ProgramKey,
    pub name: String,
    pub bundle_path: Option<PathBuf>,
}

/// One helper connection per key.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum HoldKey {
    Session,
    Program(ProgramKey),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hold {
    pub state: HoldState,
    pub spec: HoldSpec,
}

/// What reconcile compares: a different spec reopens the hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HoldSpec {
    pub deadline: Option<Deadline>,
    pub limits: LidClosedLimits,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HoldState {
    Connecting,
    Active,
    Paused(Limit),
    Reconnecting,
}

/// Why the latch is set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StopReason {
    Battery,
    Thermal,
    Override,
    Error(String),
    /// Refusal 11: this macOS cannot write `SleepDisabled`, so retrying is pointless.
    Unsupported,
}

/// System reads: all on every tick except `full_wake`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools, reason = "independent system reads")]
pub struct System {
    /// The real `SleepDisabled`.
    pub sleep_disabled: bool,
    /// The helper's ownership record exists.
    pub owned: bool,
    pub on_ac: bool,
    /// The internal battery's charge; `None` without one or while it cannot be read.
    pub battery: Option<u8>,
    pub thermal: Option<ThermalLevel>,
    /// `AppleClamshellState`; false on Macs without a lid.
    pub lid_closed: bool,
    /// `AppleClamshellCausesSleep`; false when a display is attached on power.
    pub clamshell_causes_sleep: bool,
    /// False between `NSWorkspaceWillSleep` and `NSWorkspaceDidWake`.
    pub full_wake: bool,
}

impl Default for System {
    fn default() -> System {
        System {
            sleep_disabled: false,
            owned: false,
            on_ac: true,
            battery: None,
            thermal: None,
            lid_closed: false,
            clamshell_causes_sleep: false,
            full_wake: true,
        }
    }
}

/// The tray's own assertions. `held_details` and `pending_details` are the Details string of `held`
/// and `pending`, so a new deadline re-acquires with the new text.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Local {
    pub held: KindSet,
    pub held_details: String,
    pub pending: Option<KindSet>,
    pub pending_details: String,
    /// Awake.
    pub retry_at: Option<Duration>,
}

/// One ⚠ error row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiError {
    pub kind: ErrorKind,
    /// The row's subtitle, before its fixed suffix.
    pub detail: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ErrorKind {
    /// The kind whose assertion failed.
    Local(Kind),
    Install,
    LoginItem,
    ConfigWrite,
    Uninstall,
}

/// Why `SetLocal` failed: the first kind that could not be acquired, and its `IOReturn`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalError {
    pub kind: Kind,
    pub code: Option<libcaff::IoReturn>,
}

/// What a hold's client callback, or its failed `hold()`, reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HoldUpdate {
    /// An event; `Refused` counts as `OpenFailed`.
    Event(HoldEvent),
    /// `hold()` itself failed.
    OpenFailed(ClientError),
}

impl From<HoldEvent> for HoldUpdate {
    fn from(e: HoldEvent) -> HoldUpdate {
        HoldUpdate::Event(e)
    }
}

/// What the shell reports to the reducer: ticks and polls, settings changes, menu commands,
/// sleep and wake, and the results of earlier effects.
#[derive(Debug)]
pub enum Event {
    /// After the migration.
    Started {
        config: Result<ConfigRead, Syntax>,
        login_item: bool,
        show_login_item: bool,
        sys: System,
        settings_path: PathBuf,
        zone: TimeZone,
        /// Times show on the 12-hour clock.
        clock12: bool,
    },
    /// The timer for [`next_wake`] fired.
    Tick,
    /// The lid opened or closed (the root domain's interest notification), ahead of the poll it
    /// starts.
    Lid {
        closed: bool,
        causes_sleep: bool,
    },
    /// A power source, the thermal level, or (`assertions`) some process's power assertions
    /// changed.
    Changed {
        assertions: bool,
    },
    MenuOpened,
    MenuClosed,
    /// `holders` is `None` when the watcher is off. Each holder is already attributed, with the
    /// kind of its active assertion.
    Polled {
        sys: System,
        holders: Option<Vec<(Attribution, Kind)>>,
    },
    ConfigChanged(Result<ConfigRead, Syntax>),
    LeftClick,
    Command(Cmd),
    LocalDone(Result<KindSet, LocalError>),
    HelperProbed(Verdict),
    /// The count of the helper's holds the same probe saw, posted just before its verdict.
    HelperHolds(Option<usize>),
    /// The result of `Effect::ReadOthers`.
    Others(Vec<Other>),
    Hold(HoldKey, HoldUpdate),
    InstallDone(Result<(), InstallError>),
    UninstallDone(Result<(), InstallError>),
    SaveDone(Result<(), SaveError>),
    /// The result of `Effect::WriteLoginItem`: whether the login item's plist exists after the
    /// write, and the OS error text if it failed. Writes can overlap, so the result carries the
    /// state on disk rather than a success flag.
    LoginItemDone {
        present: bool,
        error: Option<String>,
    },
    /// The result of `Effect::ReadLoginItem`.
    LoginItemRead {
        present: bool,
    },
    WillSleep,
    DidWake,
    Quit,
}

/// A menu row or the popover.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Cmd {
    /// `None`: until stopped.
    StartFor(Option<Duration>),
    /// A clock time from Custom…, resolved by the popover.
    StartUntil(Timestamp),
    Stop,
    ChangeTime(Option<Duration>),
    ChangeUntil(Timestamp),
    OpenCustom,
    CustomEntered(String),
    SetOption(Opt, bool),
    /// `[lid_closed]` limits.
    SetBatteryFloor(Floor),
    /// Custom… under Battery Floor: asks for a percent.
    OpenFloorCustom,
    SetSleepWhenHot(bool),
    SetResume(bool),
    /// Stop Session on a detached `caff` session, by its id.
    StopSession(u32),
    SetWatch(bool),
    Ignore(ProgramKey, IgnoreFor),
    Unignore(ProgramKey),
    InstallHelper,
    UninstallHelper,
    RetryHelper,
    /// Helper Isn't Running: System Settings' Login Items, where it is switched back on.
    OpenLoginItems,
    /// Sleep turned off outside caffeinate2: copies the command that turns it back on.
    CopyUndoSleepOff,
    ResumeLidClosed,
    DismissError(ErrorKind),
    OpenSettingsFile,
    OpenAbout,
    SetLoginItem(bool),
    /// The Quit row: the same as [`Event::Quit`].
    Quit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IgnoreFor {
    ThisTime,
    For(Duration),
    Always,
}

/// What the reducer asks the shell to do, in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    /// System reads and the settings `stat`; if `holders`, the snapshot and attribution too.
    Poll {
        holders: bool,
    },
    /// Make-before-break.
    SetLocal {
        want: KindSet,
        details: String,
    },
    /// Opens the hold for `key`, which has none in the model. Should a guard for the key still be
    /// alive in the shell, it drops it at the new hold's first event.
    /// event.
    HoldOpen {
        key: HoldKey,
        opts: HoldOptions,
    },
    /// Changes what the open hold for `key` asks for in place (`Hold::update`): new limits or a
    /// new deadline never risk a hold that works for a replacement that may be refused.
    HoldChange {
        key: HoldKey,
        opts: HoldOptions,
    },
    /// Drop every guard for `key`, including a replaced one still alive: release, cannot fail.
    HoldClose {
        key: HoldKey,
    },
    ProbeHelper,
    RunUninstall,
    /// Puts the text on the pasteboard.
    CopyText(String),
    /// A user notification, for what happens while nobody looks at the menu.
    Notify {
        title: String,
        body: String,
    },
    /// `caff`'s keep-awakes outside the tray: the helper's status and the session records.
    ReadOthers,
    /// SIGTERM to a detached session, then `ReadOthers`.
    StopSession(Record),
    /// While the menu is open (`true`): `Event::Others` again on every change of the helper's
    /// status, so Also Keeping Awake stays current under the pointer.
    WatchOthers(bool),
    RunInstall,
    SaveConfig(ConfigEdit),
    WriteLoginItem(bool),
    /// Whether Start at Login is on now (it can change in System Settings), after repairing a
    /// launch agent whose program is gone.
    ReadLoginItem,
    ShowCustomPopover(Ask),
    /// The About window, with the diagnostics.
    ShowAbout,
    OpenFile(PathBuf),
    OpenUrl(&'static str),
    Log(Level, String),
    Exit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Info,
    Warn,
    Error,
}

// ───────────────────────────── desired holds ─────────────────────────────

/// The kinds the tray's own assertions should hold.
///
/// While the lid is closed and that would sleep the Mac, the screen kinds are dropped: with
/// lid-closed mode keeping it awake they would leave the built-in panel reported on and the
/// session unlocked behind the lid. They come back when the lid opens.
#[must_use]
pub fn local_want(m: &Model) -> KindSet {
    let mut want = KindSet::new();
    if m.session.is_none() || m.quitting {
        return want;
    }
    let o = m.config.options;
    // Only When Plugged In gates the whole session on AC: on battery nothing is held.
    if o.plugged_in_only && !m.sys.on_ac {
        return want;
    }
    let screen = !(m.sys.lid_closed && m.sys.clamshell_causes_sleep);
    want.insert(if o.plugged_in_only {
        Kind::SystemSleep
    } else {
        Kind::IdleSystemSleep
    });
    for (on, kind) in [
        (o.screen_on && screen, Kind::IdleDisplaySleep),
        (o.screen_unlocked && screen, Kind::UserActive),
        (o.disks, Kind::DiskIdle),
    ] {
        if on {
            want.insert(kind);
        }
    }
    want
}

/// Whether the Mac is kept awake: your session holds (or wants to), a Lid-Closed Mode hold is
/// active, or sleep is off, whoever turned it off. The icon is filled while it is.
#[must_use]
pub fn awake(m: &Model) -> bool {
    m.sys.sleep_disabled
        || !local_want(m).is_empty()
        || m.holds.values().any(|h| h.state == HoldState::Active)
}

/// `qualifies(p)`: the program holds a sleep-preventing kind.
#[must_use]
pub fn qualifies(p: &Program) -> bool {
    QUALIFYING.iter().any(|k| p.kinds.contains(k))
}

/// `ignored(k)`: a This Time ignore, or a rule that applies at `now.wall`.
#[must_use]
pub fn ignored(m: &Model, key: &ProgramKey, now: Now) -> bool {
    m.this_time.contains(key) || rule_for(m, key, now).is_some()
}

/// The strongest applying rule for `key`: `always` before the latest `until`.
fn rule_for<'m>(m: &'m Model, key: &ProgramKey, now: Now) -> Option<&'m IgnoreRule> {
    Policy::of(&m.config).rule_for(key, now.wall.unix_secs())
}

/// Whether App Watcher holds Lid-Closed Mode for `p` (`caffeinate2_core::watch`, which
/// `caff status` judges by too). System programs never reach the model.
#[must_use]
pub fn watched(m: &Model, p: &Program, now: Now) -> bool {
    let this_time = m.this_time.contains(&p.key);
    Policy::of(&m.config)
        .eligible(&p.key, qualifies(p), false, this_time, now.wall.unix_secs())
        .is_ok()
}

/// The helper holds that should exist, with their specs.
#[must_use]
pub fn want(m: &Model, now: Now) -> BTreeMap<HoldKey, HoldSpec> {
    let mut want = BTreeMap::new();
    if m.quitting {
        return want;
    }
    let limits = m.config.lid_closed;
    let o = m.config.options;
    if let Some(s) = m.session
        && o.lid_closed
        && (!o.plugged_in_only || m.sys.on_ac)
    {
        let spec = HoldSpec {
            deadline: s.deadline,
            limits,
        };
        want.insert(HoldKey::Session, spec);
    }
    for p in m.programs.values() {
        if watched(m, p, now) {
            let spec = HoldSpec {
                deadline: None,
                limits,
            };
            want.insert(HoldKey::Program(p.key.clone()), spec);
        }
    }
    want
}

/// `usable(v)`: a helper that holds.
#[must_use]
pub fn usable(v: Option<Verdict>) -> bool {
    matches!(
        v,
        Some(Verdict::Stale | Verdict::Current | Verdict::Unknown)
    )
}

/// `may_open(key, m, now)`, including the start guard: a program's hold starts only while the Mac
/// is fully awake, with the lid open, a display attached on power, or another caffeinate2 hold
/// keeping sleep off, so a Power Nap dark wake never turns sleep off. An active hold continues
/// across a lid close.
#[must_use]
pub fn may_open(key: &HoldKey, m: &Model, now: Now) -> bool {
    may_open_with(key, m, now, any_active(m))
}

fn any_active(m: &Model) -> bool {
    m.holds.values().any(|h| h.state == HoldState::Active)
}

fn may_open_with(key: &HoldKey, m: &Model, now: Now, any_active: bool) -> bool {
    let s = m.sys;
    m.stopped.is_none()
        && usable(m.verdict)
        && m.hold_retry_at.is_none_or(|t| now.awake >= t)
        && (*key == HoldKey::Session
            || (s.full_wake
                && (!s.lid_closed
                    || !s.clamshell_causes_sleep
                    || any_active
                    || (s.sleep_disabled && s.owned))))
}

/// The helper's ownership record and `SleepDisabled` are left over: no caffeinate2 hold needs
/// them, because the helper holds nothing or is not running, and the tray has no hold of its own
/// that a probe might have missed.
#[must_use]
pub fn stranded(m: &Model) -> bool {
    m.sys.sleep_disabled
        && m.sys.owned
        && m.holds.is_empty()
        && (m.helper_holds == Some(0)
            || matches!(m.verdict, Some(Verdict::NotRunning | Verdict::NotInstalled)))
}

/// `lid_requested`: something asks for lid-closed mode.
#[must_use]
pub fn lid_requested(m: &Model) -> bool {
    (m.session.is_some() && m.config.options.lid_closed) || m.config.watch.enabled
}

#[must_use]
pub fn hold_options(m: &Model, key: &HoldKey, spec: &HoldSpec, now: Now) -> HoldOptions {
    let (name, on_behalf_of, program) = match key {
        HoldKey::Session => (strings::HOLD_SESSION.to_owned(), None, None),
        HoldKey::Program(k) => {
            let p = m.programs.get(k);
            let name = p.map_or_else(|| display_name(m, k), |p| p.name.clone());
            let pid = p.and_then(|p| p.pids.first().copied());
            (
                strings::fill(strings::HOLD_PROGRAM, &[("name", &name)]),
                pid,
                Some(k.as_str().to_owned()),
            )
        }
    };
    HoldOptions {
        // A deadline is judged on the tick, so one can be just past here; the helper needs ≥ 1 s.
        deadline: spec
            .deadline
            .map(|d| d.cont.saturating_sub(now.cont).max(Duration::from_secs(1))),
        battery_floor: spec.limits.battery_floor.percent_or_zero(),
        thermal: spec.limits.sleep_when_hot,
        resume: spec.limits.resume,
        on_behalf_of,
        name: Some(name),
        program,
    }
}

/// A program's name for a key that may not be listed: a rule's name, else the key without its
/// `app:`/`cmd:` prefix.
fn display_name(m: &Model, key: &ProgramKey) -> String {
    if let Some(p) = m.programs.get(key) {
        return p.name.clone();
    }
    m.config
        .ignore
        .iter()
        .find(|r| r.program == *key)
        .and_then(|r| r.name.clone())
        .unwrap_or_else(|| key.as_str().get(4..).unwrap_or_default().to_owned())
}

/// The Details string of the local assertions.
fn local_details(m: &Model, now: Now) -> String {
    match m.session.and_then(|s| s.deadline) {
        Some(d) => strings::fill(
            strings::LOCAL_DETAILS_UNTIL,
            &[("time", &view::clock_time(m, d.wall, now))],
        ),
        None if m.session.is_some() => strings::LOCAL_DETAILS.to_owned(),
        None => String::new(),
    }
}

// ───────────────────────────── update ─────────────────────────────

/// Applies one event and returns what the shell must do, in order.
pub fn update(m: &mut Model, e: Event, now: Now) -> Vec<Effect> {
    let mut fx = Vec::new();
    match e {
        Event::Started {
            config,
            login_item,
            show_login_item,
            sys,
            settings_path,
            zone,
            clock12,
        } => {
            m.zone = zone;
            m.clock12 = clock12;
            m.sys = sys;
            m.login_item = login_item;
            m.show_login_item = show_login_item;
            m.settings_path = settings_path;
            apply_config(m, config, &mut fx);
            probe(m, now, &mut fx);
        }
        Event::Tick => {
            end_at_deadline(m, now, &mut fx);
            poll(m, wants_holders(m), now, &mut fx);
            if lid_requested(m) && !usable(m.verdict) && m.probe_at.is_none_or(|t| now.awake >= t) {
                probe(m, now, &mut fx);
                m.probe_at = Some(now.awake + RETRY);
            }
        }
        Event::Lid {
            closed,
            causes_sleep,
        } => {
            // At once, so the screen kinds go before the Mac can sleep; the poll confirms it.
            m.sys.lid_closed = closed;
            m.sys.clamshell_causes_sleep = causes_sleep;
            poll(m, wants_holders(m), now, &mut fx);
        }
        Event::Changed { assertions } => {
            poll(m, assertions && wants_holders(m), now, &mut fx);
        }
        Event::MenuOpened => menu_opened(m, now, &mut fx),
        Event::MenuClosed => {
            m.menu_open = false;
            m.preventing.clear();
            fx.push(Effect::WatchOthers(false));
        }
        Event::Polled { sys, holders } => {
            // The record appearing or going is the helper starting or ending a hold, or a crash:
            // what it holds now tells a stranded record from a working one.
            if sys.owned != m.sys.owned {
                probe(m, now, &mut fx);
            }
            polled(m, sys, holders, now);
        }
        Event::ConfigChanged(read) => apply_config(m, read, &mut fx),
        Event::LeftClick => left_click(m, now, &mut fx),
        Event::Command(cmd) => command(m, cmd, now, &mut fx),
        Event::LocalDone(result) => local_done(m, result, now, &mut fx),
        Event::HelperProbed(v) => {
            if m.verdict != Some(v) {
                fx.push(Effect::Log(Level::Info, format!("helper verdict: {v:?}")));
            }
            m.verdict = Some(v);
        }
        Event::HelperHolds(n) => m.helper_holds = n,
        Event::Others(others) => m.others = others,
        Event::Hold(key, u) => hold_update(m, &key, u, now, &mut fx),
        Event::InstallDone(result) => install_done(m, result, now, &mut fx),
        Event::UninstallDone(result) => uninstall_done(m, result, now, &mut fx),
        Event::SaveDone(result) => match result {
            Ok(()) => m.errors.retain(|e| e.kind != ErrorKind::ConfigWrite),
            Err(SaveError::Blocked(syntax)) => apply_config(m, Err(syntax), &mut fx),
            Err(SaveError::Io(e)) => {
                add_error(m, ErrorKind::ConfigWrite, e.to_string(), now, &mut fx);
            }
        },
        Event::LoginItemRead { present } => m.login_item = present,
        Event::LoginItemDone { present, error } => {
            m.login_item = present;
            match error {
                None => m.errors.retain(|e| e.kind != ErrorKind::LoginItem),
                Some(msg) => add_error(m, ErrorKind::LoginItem, msg, now, &mut fx),
            }
        }
        Event::WillSleep => m.sys.full_wake = false,
        Event::DidWake => {
            m.sys.full_wake = true;
            end_at_deadline(m, now, &mut fx);
            poll(m, wants_holders(m), now, &mut fx);
            probe(m, now, &mut fx);
        }
        Event::Quit => quit(m, &mut fx),
    }
    reconcile(m, now, &mut fx);
    fx
}

fn command(m: &mut Model, cmd: Cmd, now: Now, fx: &mut Vec<Effect>) {
    match cmd {
        Cmd::StartFor(len) | Cmd::ChangeTime(len) => set_time(m, len, now, fx),
        Cmd::StartUntil(t) | Cmd::ChangeUntil(t) => set_time(m, Some(until_len(t, now)), now, fx),
        Cmd::Stop => {
            if m.session.is_some() {
                stop(m, fx);
            }
        }
        Cmd::OpenCustom => fx.push(Effect::ShowCustomPopover(Ask::Time)),
        Cmd::OpenFloorCustom => fx.push(Effect::ShowCustomPopover(Ask::Floor)),
        Cmd::CustomEntered(text) => {
            if let Some(Ok(secs)) = duration::parse_parts(text.trim()) {
                set_time(m, Some(Duration::from_secs(secs)), now, fx);
                // Recent rows are the file's: while it cannot be written they stay as read.
                if m.writes_blocked {
                    return;
                }
                let recent = &mut m.config.recent;
                // A hand-written `90m` and a typed `1h30m` are the same row.
                recent.retain(|r| duration::parse_parts(r) != Some(Ok(secs)));
                recent.insert(0, When::Duration(secs).to_string());
                recent.truncate(settings::RECENT_MAX);
                let edit = ConfigEdit::SetRecent(recent.clone());
                save(m, edit, fx);
            }
        }
        Cmd::SetOption(opt, on) => {
            m.config.options.set(opt, on);
            if opt == Opt::LidClosed && on {
                m.stopped = None;
                install(m, false, fx);
            }
            save(m, ConfigEdit::SetOption(opt, on), fx);
        }
        Cmd::SetBatteryFloor(_) | Cmd::SetSleepWhenHot(_) | Cmd::SetResume(_) => {
            set_limit(m, &cmd, fx);
        }
        Cmd::StopSession(id) => stop_session(m, id, fx),
        Cmd::SetWatch(on) => {
            m.config.watch.enabled = on;
            if on {
                m.stopped = None;
                m.preventing.clear();
                install(m, false, fx);
            } else {
                m.programs.clear();
                m.this_time.clear();
            }
            save(m, ConfigEdit::SetWatch(on), fx);
        }
        Cmd::Ignore(key, IgnoreFor::ThisTime) => {
            m.this_time.insert(key);
        }
        Cmd::Ignore(key, choice) => {
            let until = match choice {
                IgnoreFor::For(d) => {
                    let secs = i64::try_from(d.as_secs()).unwrap_or(i64::MAX);
                    Until::At(now.wall.unix_secs().saturating_add(secs))
                }
                IgnoreFor::Always | IgnoreFor::ThisTime => Until::Always,
            };
            let rule = IgnoreRule {
                name: Some(display_name(m, &key)),
                program: key,
                until,
            };
            m.config.ignore.retain(|r| r.program != rule.program);
            m.config.ignore.push(rule.clone());
            save(m, ConfigEdit::Ignore(rule), fx);
        }
        Cmd::Unignore(key) => {
            m.this_time.remove(&key);
            // A rule is the file's: while it cannot be written the rule stays (its rows are
            // disabled; this guards a click on a menu drawn before the file broke).
            if !m.writes_blocked {
                m.config.ignore.retain(|r| r.program != key);
                save(m, ConfigEdit::Unignore(key), fx);
            }
        }
        Cmd::InstallHelper => install(m, true, fx),
        Cmd::UninstallHelper => {
            if installed(m.verdict) && !m.installing && !m.uninstalling {
                m.uninstalling = true;
                fx.push(Effect::RunUninstall);
            }
        }
        Cmd::OpenLoginItems => fx.push(Effect::OpenUrl(LOGIN_ITEMS_URL)),
        Cmd::CopyUndoSleepOff => fx.push(Effect::CopyText(strings::UNDO_SLEEP_OFF.to_owned())),
        Cmd::RetryHelper => {
            m.hold_retry_at = None;
            m.probe_at = None;
            probe(m, now, fx);
        }
        Cmd::ResumeLidClosed => m.stopped = None,
        Cmd::DismissError(kind) => m.errors.retain(|e| e.kind != kind),
        Cmd::OpenSettingsFile => fx.push(Effect::OpenFile(m.settings_path.clone())),
        Cmd::OpenAbout => fx.push(Effect::ShowAbout),
        Cmd::SetLoginItem(on) => {
            m.login_item = on;
            fx.push(Effect::WriteLoginItem(on));
        }
        Cmd::Quit => quit(m, fx),
    }
}

/// Starts the helper's install: from Install or Update Helper… (`update`, which also replaces a
/// helper from another build), and at once when Lid-Closed Mode or App Watcher is turned on with
/// no helper that can serve it, so turning it on is the one step.
fn install(m: &mut Model, update: bool, fx: &mut Vec<Effect>) {
    let offered = match m.verdict {
        Some(Verdict::NotInstalled | Verdict::Incompatible) => true,
        Some(Verdict::Stale) => update,
        _ => false,
    };
    if offered && !m.installing && !m.uninstalling {
        m.installing = true;
        fx.push(Effect::RunInstall);
    }
}

/// A helper is installed (if perhaps not running) that Uninstall Helper… can remove.
#[must_use]
pub fn installed(v: Option<Verdict>) -> bool {
    matches!(
        v,
        Some(Verdict::Current | Verdict::Stale | Verdict::Incompatible | Verdict::NotRunning)
    )
}

/// Stop Session: signals the session the menu listed with this id, if it still does.
fn stop_session(m: &Model, id: u32, fx: &mut Vec<Effect>) {
    let record = m
        .others
        .iter()
        .find_map(|o| o.session.as_ref().filter(|r| r.id == id));
    if let Some(r) = record {
        fx.push(Effect::Log(
            Level::Info,
            format!("stopping caff session {id} (pid {})", r.pid),
        ));
        fx.push(Effect::StopSession(r.clone()));
    }
}

/// A Lid-Closed Safety row. The limits are the file's: while it cannot be written they stay as
/// read (their rows are disabled; this guards a click on a menu drawn before the file broke). A
/// change reaches open Lid-Closed Mode holds in this update's reconcile.
fn set_limit(m: &mut Model, cmd: &Cmd, fx: &mut Vec<Effect>) {
    if m.writes_blocked {
        return;
    }
    let limits = &mut m.config.lid_closed;
    let edit = match *cmd {
        Cmd::SetBatteryFloor(floor) => {
            limits.battery_floor = floor;
            ConfigEdit::SetBatteryFloor(floor)
        }
        Cmd::SetSleepWhenHot(on) => {
            limits.sleep_when_hot = on;
            ConfigEdit::SetSleepWhenHot(on)
        }
        Cmd::SetResume(on) => {
            limits.resume = on;
            ConfigEdit::SetResume(on)
        }
        _ => return,
    };
    save(m, edit, fx);
}

/// `L = max(1 s, ceil(t − now.wall))`.
fn until_len(t: Timestamp, now: Now) -> Duration {
    let left = t.0.saturating_sub(now.wall.0);
    let secs = left.as_secs() + u64::from(left.subsec_nanos() > 0);
    Duration::from_secs(secs.max(1))
}

/// Starts a session when off; when on, restarts its time from now.
fn set_time(m: &mut Model, len: Option<Duration>, now: Now, fx: &mut Vec<Effect>) {
    let deadline = len.map(|d| Deadline {
        cont: now.cont + d,
        wall: now.wall + d,
    });
    if let Some(s) = &mut m.session {
        s.deadline = deadline;
        return;
    }
    if m.config.options.lid_closed {
        m.stopped = None;
    }
    m.session = Some(Session {
        started_wall: now.wall,
        deadline,
    });
    fx.push(Effect::Log(Level::Info, "session started".to_owned()));
}

/// Toggles your session. With Click Also Stops Programs the click is a stop button for whatever
/// the tray keeps awake: while your session runs or a program has a hold, it ends the session and
/// ignores each held program This Time, which closes its hold in this update's reconcile. Only
/// when neither is true does it start a session. A program counts while it has a hold in any
/// state, paused included, since a paused hold resumes by itself; a program still waiting for its
/// hold keeps nothing awake yet. Rules in the file are never touched: This Time lives in memory
/// and ends with the program's episode. The tooltip says which of these the next click does
/// (`view`'s `click_hint`), and with Left-Click Opens Menu the shell sends no `LeftClick` at all.
fn left_click(m: &mut Model, now: Now, fx: &mut Vec<Effect>) {
    let held: Vec<ProgramKey> = if m.config.options.click_stops_programs {
        m.holds
            .keys()
            .filter_map(|k| match k {
                HoldKey::Program(p) => Some(p.clone()),
                HoldKey::Session => None,
            })
            .collect()
    } else {
        Vec::new()
    };
    if m.session.is_none() && held.is_empty() {
        set_time(m, None, now, fx);
        return;
    }
    if m.session.is_some() {
        stop(m, fx);
    }
    for key in held {
        fx.push(Effect::Log(
            Level::Info,
            format!("ignored this time by the click: {}", display_name(m, &key)),
        ));
        m.this_time.insert(key);
    }
}

fn stop(m: &mut Model, fx: &mut Vec<Effect>) {
    m.session = None;
    fx.push(Effect::Log(Level::Info, "session stopped".to_owned()));
}

fn menu_opened(m: &mut Model, now: Now, fx: &mut Vec<Effect>) {
    m.menu_open = true;
    end_at_deadline(m, now, fx);
    poll(m, wants_holders(m), now, fx);
    if m.show_login_item {
        fx.push(Effect::ReadLoginItem);
    }
    fx.push(Effect::ReadOthers);
    fx.push(Effect::WatchOthers(true));
    // The helper may have been replaced (an upgrade) or stopped since the last probe.
    if m.probed_at
        .is_none_or(|t| now.awake.saturating_sub(t) >= RETRY)
    {
        probe(m, now, fx);
    }
}

fn install_done(m: &mut Model, result: Result<(), InstallError>, now: Now, fx: &mut Vec<Effect>) {
    m.installing = false;
    match result {
        // A user action, as RetryHelper: the new helper may be held at once.
        Ok(()) => {
            m.hold_retry_at = None;
            probe(m, now, fx);
        }
        Err(InstallError::Cancelled) => {}
        Err(e) => add_error(m, ErrorKind::Install, strings::install_error(&e), now, fx),
    }
}

fn uninstall_done(m: &mut Model, result: Result<(), InstallError>, now: Now, fx: &mut Vec<Effect>) {
    m.uninstalling = false;
    match result {
        Ok(()) | Err(InstallError::Cancelled) => {}
        Err(e) => add_error(m, ErrorKind::Uninstall, strings::install_error(&e), now, fx),
    }
    probe(m, now, fx);
}

fn probe(m: &mut Model, now: Now, fx: &mut Vec<Effect>) {
    m.probed_at = Some(now.awake);
    fx.push(Effect::ProbeHelper);
}

/// A poll reads the holders for App Watcher, and while the menu is open for its list of the apps
/// keeping the Mac awake.
fn wants_holders(m: &Model) -> bool {
    m.config.watch.enabled || m.menu_open
}

fn poll(m: &mut Model, holders: bool, now: Now, fx: &mut Vec<Effect>) {
    m.last_poll = Some(now.awake);
    fx.push(Effect::Poll { holders });
}

fn end_at_deadline(m: &mut Model, now: Now, fx: &mut Vec<Effect>) {
    if m.session
        .and_then(|s| s.deadline)
        .is_some_and(|d| now.cont >= d.cont)
    {
        session_ended(m, fx);
    }
}

/// Changes go to the model first; the file only while writes are allowed.
fn save(m: &Model, edit: ConfigEdit, fx: &mut Vec<Effect>) {
    if !m.writes_blocked {
        fx.push(Effect::SaveConfig(edit));
    }
}

fn apply_config(m: &mut Model, read: Result<ConfigRead, Syntax>, fx: &mut Vec<Effect>) {
    match read {
        Ok(read) => {
            m.config = read.config;
            m.writes_blocked = false;
            m.config_problem = (!read.warnings.is_empty() || !read.unknown_keys.is_empty())
                .then_some(ConfigProblem::Values {
                    warnings: read.warnings,
                    unknown_keys: read.unknown_keys,
                });
            if !m.config.watch.enabled {
                m.programs.clear();
                m.this_time.clear();
            }
            fx.push(Effect::Log(Level::Info, "settings read".to_owned()));
        }
        Err(syntax) => {
            // The last good options, programs, recent and ignores stay; `[lid_closed]` takes its
            // defaults, as caff does with a broken file.
            m.config.lid_closed = LidClosedLimits::default();
            m.writes_blocked = true;
            fx.push(Effect::Log(
                Level::Warn,
                format!("settings file does not parse: {}", syntax.msg),
            ));
            m.config_problem = Some(ConfigProblem::Syntax(syntax));
        }
    }
}

fn polled(m: &mut Model, sys: System, holders: Option<Vec<(Attribution, Kind)>>, now: Now) {
    let full_wake = m.sys.full_wake;
    m.sys = System { full_wake, ..sys };
    let Some(holders) = holders else {
        return;
    };
    let qualifying = holders
        .into_iter()
        .filter(|(_, kind)| QUALIFYING.contains(kind));
    let seen = attribution::merge(qualifying);
    if !m.config.watch.enabled {
        // Shown only: with App Watcher off nothing is held for them.
        m.preventing = seen
            .into_values()
            .map(|merged| Preventer {
                key: merged.key,
                name: merged.name,
                bundle_path: merged.app.map(|a| a.path),
            })
            .collect();
        return;
    }
    for p in m.programs.values_mut() {
        p.seen_last_poll = false;
    }
    for (key, merged) in seen {
        let p = m.programs.entry(key.clone()).or_insert_with(|| Program {
            key,
            name: String::new(),
            bundle_path: None,
            kinds: KindSet::new(),
            pids: BTreeSet::new(),
            episode_start: now.cont,
            last_seen: now.awake,
            seen_last_poll: true,
        });
        p.name = merged.name;
        p.bundle_path = merged.app.map(|a| a.path);
        p.kinds = merged.kinds;
        p.pids = merged.pids;
        p.last_seen = now.awake;
        p.seen_last_poll = true;
    }
    let gone: Vec<ProgramKey> = m
        .programs
        .values()
        .filter(|p| now.awake.saturating_sub(p.last_seen) > GRACE)
        .map(|p| p.key.clone())
        .collect();
    for key in gone {
        m.programs.remove(&key);
        m.this_time.remove(&key);
    }
}

fn local_done(m: &mut Model, result: Result<KindSet, LocalError>, now: Now, fx: &mut Vec<Effect>) {
    let details = std::mem::take(&mut m.local.pending_details);
    m.local.pending = None;
    match result {
        Ok(held) => {
            m.local.held = held;
            m.local.held_details = details;
            m.local.retry_at = None;
            m.errors.retain(|e| !matches!(e.kind, ErrorKind::Local(_)));
        }
        Err(e) => {
            m.local.retry_at = Some(now.awake + RETRY);
            let detail = strings::io_return(e.code);
            add_error(m, ErrorKind::Local(e.kind), detail, now, fx);
        }
    }
}

fn hold_update(m: &mut Model, key: &HoldKey, u: HoldUpdate, now: Now, fx: &mut Vec<Effect>) {
    let Some(hold) = m.holds.get_mut(key) else {
        return;
    };
    // With the floor off no battery limit can trip: a battery ending is from a hold opened with an
    // older floor, and the hold reopens with the current one instead of latching.
    let floor_off = m.config.lid_closed.battery_floor == Floor::Off;
    let ended = match u {
        HoldUpdate::Event(HoldEvent::Active) => {
            let back = hold.state == HoldState::Reconnecting;
            hold.state = HoldState::Active;
            m.hold_retry_at = None;
            // Back after a reconnect: the helper restarted, perhaps as a new build.
            if back {
                probe(m, now, fx);
            }
            return;
        }
        HoldUpdate::Event(HoldEvent::Paused(l)) => {
            let was = hold.state;
            hold.state = HoldState::Paused(l);
            // Once per limit: the other holds that pause with it say nothing more.
            let others_paused = m
                .holds
                .iter()
                .any(|(k, h)| k != key && h.state == HoldState::Paused(l));
            if was != HoldState::Paused(l) && !others_paused {
                notify_limit(m, l, false, fx);
            }
            return;
        }
        HoldUpdate::Event(HoldEvent::Reconnecting) => {
            hold.state = HoldState::Reconnecting;
            return;
        }
        HoldUpdate::OpenFailed(ClientError::Refused { code: 3, .. })
        | HoldUpdate::Event(
            HoldEvent::Refused(ClientError::Refused { code: 3, .. })
            | HoldEvent::Ended(EndReason::Battery),
        ) => (!floor_off).then_some(StopReason::Battery),
        HoldUpdate::OpenFailed(ClientError::Refused { code: 4, .. })
        | HoldUpdate::Event(
            HoldEvent::Refused(ClientError::Refused { code: 4, .. })
            | HoldEvent::Ended(EndReason::Thermal),
        ) => Some(StopReason::Thermal),
        HoldUpdate::OpenFailed(ClientError::Refused { code: 11, .. })
        | HoldUpdate::Event(HoldEvent::Refused(ClientError::Refused { code: 11, .. })) => {
            Some(StopReason::Unsupported)
        }
        HoldUpdate::OpenFailed(_)
        | HoldUpdate::Event(HoldEvent::Refused(_) | HoldEvent::Ended(EndReason::HelperGone)) => {
            m.hold_retry_at = Some(now.awake + RETRY);
            // This probe counts as the tick's, so the two do not double up.
            m.probe_at = Some(now.awake + RETRY);
            probe(m, now, fx);
            None
        }
        HoldUpdate::Event(HoldEvent::Ended(EndReason::Deadline)) => {
            // When the session's deadline is due, the session ends with its hold rather than
            // reopening it for the moment left. Otherwise the deadline was an older hold's (the
            // time changed since), and the hold reopens.
            let due = |d: Deadline| now.cont + POLL >= d.cont;
            if *key == HoldKey::Session && m.session.and_then(|s| s.deadline).is_some_and(due) {
                session_ended(m, fx);
            }
            None
        }
        HoldUpdate::Event(HoldEvent::Ended(EndReason::Override)) => Some(StopReason::Override),
        HoldUpdate::Event(HoldEvent::Ended(EndReason::Error(token))) => {
            Some(StopReason::Error(token))
        }
    };
    // A replaced hold's old guard lives until the new hold's first event, so this event may be the
    // old guard's while the new one connects. Closing drops both, so no guard outlives its record;
    // reconcile reopens the key if it is still wanted and may open.
    m.holds.remove(key);
    fx.push(Effect::HoldClose { key: key.clone() });
    if let Some(reason) = ended {
        fx.push(Effect::Log(
            Level::Warn,
            format!("lid-closed mode stopped: {reason:?}"),
        ));
        if m.stopped.is_none() {
            match reason {
                StopReason::Battery => notify_limit(m, Limit::Battery, true, fx),
                StopReason::Thermal => notify_limit(m, Limit::Thermal, true, fx),
                StopReason::Override | StopReason::Error(_) | StopReason::Unsupported => {}
            }
        }
        m.stopped = Some(reason);
    }
}

/// The notification for a limit that paused (`stopped`: ended) Lid-Closed Mode.
fn notify_limit(m: &Model, limit: Limit, stopped: bool, fx: &mut Vec<Effect>) {
    let floor = m
        .config
        .lid_closed
        .battery_floor
        .percent_or_zero()
        .to_string();
    let resume = battery_resume_at(m);
    let (title, body) = match (limit, stopped) {
        (Limit::Battery, false) if resume.is_some() => {
            (strings::NOTE_PAUSED, strings::NOTE_PAUSED_BATTERY)
        }
        (Limit::Battery, false) => (strings::NOTE_PAUSED, strings::NOTE_PAUSED_BATTERY_AC),
        (Limit::Thermal, false) => (strings::NOTE_PAUSED, strings::NOTE_PAUSED_THERMAL),
        (Limit::Battery, true) => (strings::NOTE_STOPPED, strings::NOTE_STOPPED_BATTERY),
        (Limit::Thermal, true) => (strings::NOTE_STOPPED, strings::NOTE_STOPPED_THERMAL),
    };
    fx.push(Effect::Notify {
        title: title.to_owned(),
        body: strings::fill(
            body,
            &[
                ("floor", &floor),
                (
                    "resume",
                    &resume.map_or_else(String::new, |p| p.to_string()),
                ),
            ],
        ),
    });
}

/// The charge at which a battery pause resumes while still unplugged (the helper's rule: the
/// configured floor plus `BATTERY_RESUME_MARGIN`), or `None` when the floor is off or too high
/// to clear, so only AC resumes it.
pub(super) fn battery_resume_at(m: &Model) -> Option<u8> {
    let floor = m.config.lid_closed.battery_floor.percent_or_zero();
    let at = u16::from(floor) + u16::from(caffeinate2_ipc::proto::BATTERY_RESUME_MARGIN);
    (floor > 0 && at <= 100).then(|| u8::try_from(at).unwrap_or(100))
}

/// Your timed session reached its deadline.
fn session_ended(m: &mut Model, fx: &mut Vec<Effect>) {
    m.session = None;
    fx.push(Effect::Log(
        Level::Info,
        "session ended at deadline".to_owned(),
    ));
    fx.push(Effect::Notify {
        title: strings::NOTE_ENDED.to_owned(),
        body: strings::NOTE_ENDED_BODY.to_owned(),
    });
}

fn add_error(m: &mut Model, kind: ErrorKind, detail: String, now: Now, fx: &mut Vec<Effect>) {
    m.errors.retain(|e| e.kind != kind);
    let due = m
        .error_logged
        .get(&kind)
        .is_none_or(|t| now.awake.saturating_sub(*t) >= ERROR_LOG_INTERVAL);
    if due {
        m.error_logged.insert(kind, now.awake);
        fx.push(Effect::Log(Level::Error, format!("{kind:?}: {detail}")));
    }
    m.errors.insert(0, UiError { kind, detail });
}

fn quit(m: &mut Model, fx: &mut Vec<Effect>) {
    m.quitting = true;
    m.session = None;
    for key in std::mem::take(&mut m.holds).into_keys() {
        fx.push(Effect::HoldClose { key });
    }
    fx.push(Effect::SetLocal {
        want: KindSet::new(),
        details: String::new(),
    });
    m.local.pending = Some(KindSet::new());
    m.local.pending_details = String::new();
    fx.push(Effect::Exit);
}

// ───────────────────────────── the timer ─────────────────────────────

/// How long until the next moment the reducer waits for, so the shell's one timer fires then and
/// sends [`Event::Tick`]; `None` when nothing is waited for, which is the idle state: no session
/// with a deadline, App Watcher off, the menu closed and no retry pending.
///
/// The moments: the session's deadline and each minute boundary of its countdown; a failed
/// open's, probe's or local assertion's retry; a releasing program's grace; the end of an ignore
/// rule; and the safety-net poll while App Watcher is on or the menu is open. Awake-clock moments
/// are converted as if the Mac stays awake; the timer counts on the continuous clock, so after a
/// sleep it fires early, and the tick only re-arms it.
#[must_use]
pub fn next_wake(m: &Model, now: Now) -> Option<Duration> {
    let mut next: Option<Duration> = None;
    let mut at = |wait: Option<Duration>| {
        if let Some(wait) = wait.filter(|w| !w.is_zero()) {
            next = Some(next.map_or(wait, |n| n.min(wait)));
        }
    };
    let awake = |t: Option<Duration>| t.and_then(|t| t.checked_sub(now.awake));
    if let Some(d) = m.session.and_then(|s| s.deadline) {
        let left = d.cont.saturating_sub(now.cont);
        at(Some(left));
        // The countdown shows whole minutes rounded up: it changes as `left` crosses one.
        let minute = Duration::from_mins(1).as_nanos();
        let into = u64::try_from(left.as_nanos() % minute).unwrap_or(0);
        at(Some(if into == 0 {
            Duration::from_mins(1)
        } else {
            Duration::from_nanos(into)
        }));
    }
    let wanted_missing = want(m, now).keys().any(|k| !m.holds.contains_key(k));
    if wanted_missing {
        at(awake(m.hold_retry_at));
    }
    if lid_requested(m) && !usable(m.verdict) {
        at(awake(m.probe_at));
    }
    if local_want(m) != m.local.held {
        at(awake(m.local.retry_at));
    }
    for p in m.programs.values().filter(|p| !p.seen_last_poll) {
        // `polled` drops a program once strictly more than GRACE has passed.
        at(awake(Some(p.last_seen + GRACE + Duration::from_millis(1))));
    }
    if m.config.watch.enabled {
        let wall = now.wall.unix_secs();
        for r in &m.config.ignore {
            if let Until::At(t) = r.until
                && t > wall
            {
                let secs = u64::try_from(t - wall).unwrap_or(u64::MAX);
                let sub = now.wall.0.subsec_nanos();
                at(Some(
                    Duration::from_secs(secs).saturating_sub(Duration::from_nanos(sub.into())),
                ));
            }
        }
    }
    let refresh = if m.menu_open {
        Some(MENU_REFRESH)
    } else if m.config.watch.enabled {
        Some(SAFETY_NET)
    } else {
        None
    };
    if let Some(every) = refresh {
        let since = m
            .last_poll
            .map_or(Duration::ZERO, |t| now.awake.saturating_sub(t));
        at(Some(every.saturating_sub(since).max(WAKE_MARGIN)));
    }
    next.map(|n| n + WAKE_MARGIN)
}

/// Compares the desired holds with the actual ones and issues `SetLocal`, `HoldOpen`,
/// `HoldChange` and `HoldClose`: opens before closes, so a hand-over never clears
/// `SleepDisabled` in between. A hold whose spec changed is changed in place, whatever its state
/// and whether or not a new one could open now.
fn reconcile(m: &mut Model, now: Now, fx: &mut Vec<Effect>) {
    if m.local.pending.is_none() {
        let want = local_want(m);
        let details = local_details(m, now);
        let differs = want != m.local.held || (!want.is_empty() && details != m.local.held_details);
        // Releasing never waits for the retry.
        let allowed = want.is_empty() || m.local.retry_at.is_none_or(|t| now.awake >= t);
        if differs && allowed {
            fx.push(Effect::SetLocal {
                want: want.clone(),
                details: details.clone(),
            });
            m.local.pending = Some(want);
            m.local.pending_details = details;
        }
    }

    let want = want(m, now);
    let active = any_active(m);
    for (key, spec) in &want {
        match m.holds.get(key).map(|h| h.spec) {
            Some(held) if held == *spec => continue,
            Some(_) => {
                let opts = hold_options(m, key, spec, now);
                fx.push(Effect::Log(
                    Level::Info,
                    format!("hold change: {}", opts.name.as_deref().unwrap_or_default()),
                ));
                fx.push(Effect::HoldChange {
                    key: key.clone(),
                    opts,
                });
                if let Some(h) = m.holds.get_mut(key) {
                    h.spec = *spec;
                }
                continue;
            }
            None if !may_open_with(key, m, now, active) => continue,
            None => {}
        }
        let opts = hold_options(m, key, spec, now);
        fx.push(Effect::Log(
            Level::Info,
            format!("hold open: {}", opts.name.as_deref().unwrap_or_default()),
        ));
        fx.push(Effect::HoldOpen {
            key: key.clone(),
            opts,
        });
        let hold = Hold {
            state: HoldState::Connecting,
            spec: *spec,
        };
        m.holds.insert(key.clone(), hold);
    }
    let closing: Vec<HoldKey> = m
        .holds
        .keys()
        .filter(|k| !want.contains_key(k))
        .cloned()
        .collect();
    for key in closing {
        m.holds.remove(&key);
        let name = match &key {
            HoldKey::Session => strings::HOLD_SESSION.to_owned(),
            HoldKey::Program(k) => display_name(m, k),
        };
        fx.push(Effect::Log(Level::Info, format!("hold close: {name}")));
        fx.push(Effect::HoldClose { key });
    }
}
