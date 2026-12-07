//! `view()`: the status item and the whole menu from the model. The `insta` snapshots of
//! `core/tests/view.rs` are its string contract.

use std::path::PathBuf;
use std::time::Duration;

use libcaff::Kind;

use super::strings::{self as s, fill};
use super::{
    Cmd, ConfigProblem, ErrorKind, HoldKey, HoldState, IGNORE_FOR, IgnoreFor, Limit, Model, Now,
    PRESETS, Program, StopReason, Timestamp, UiError, Verdict, awake, ignored, installed,
    lid_requested, rule_for, usable,
};
use caffeinate2_core::attribution::ProgramKey;
use caffeinate2_core::duration;
use caffeinate2_core::settings::{Floor, Opt, Until};
use caffeinate2_sys::system::ThermalLevel;
use jiff::tz::TimeZone;

/// What the shell shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct View {
    pub icon: Icon,
    /// The countdown beside the icon; empty when none.
    pub title: String,
    /// Also the accessibility label.
    pub tooltip: String,
    pub menu: Vec<Item>,
}

/// The status item alone: what changes while the menu is closed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Button {
    pub icon: Icon,
    pub title: String,
    pub tooltip: String,
}

/// The menu bar icon: an outline cup while the Mac sleeps normally, a filled one while it is kept
/// awake, by your session or by Lid-Closed Mode alike (the header and tooltip say which), a bar
/// under the cup while your own session runs, and a coloured dot when something needs attention.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Icon {
    pub awake: bool,
    /// Your own session (Keep Awake) runs: the bar under the cup.
    pub session: bool,
    pub badge: Option<Badge>,
}

/// The dot on the icon, by the most serious problem row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Badge {
    /// Amber: something to set up or a limit that stopped Lid-Closed Mode.
    Attention,
    /// Red: something failed, or sleep is off without a caffeinate2 hold that needs it.
    Alert,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Item {
    Header(String),
    Separator,
    Row {
        id: ItemId,
        title: String,
        subtitle: Option<String>,
        image: Option<Image>,
        state: Check,
        enabled: bool,
        key_equiv: Option<KeyEquiv>,
        submenu: Option<Vec<Item>>,
        cmd: Option<Cmd>,
    },
}

/// A row's stable identity across views, so the shell can update rows in place while the menu is
/// open.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ItemId(pub String);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Image {
    /// `exclamationmark.triangle`.
    Warning,
    /// The icon of the app at this bundle path.
    App(PathBuf),
    /// The icon of the app with this bundle id (an ignored app that is not running).
    AppId(String),
}

/// `None` is a row that is not a checkbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Check {
    None,
    Off,
    On,
}

/// ⌘ plus this key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyEquiv(pub char);

struct Row {
    id: String,
    title: String,
    subtitle: Option<String>,
    image: Option<Image>,
    state: Check,
    enabled: bool,
    key_equiv: Option<KeyEquiv>,
    submenu: Option<Vec<Item>>,
    cmd: Option<Cmd>,
}

impl Row {
    fn new(id: impl Into<String>, title: impl Into<String>) -> Row {
        Row {
            id: id.into(),
            title: title.into(),
            subtitle: None,
            image: None,
            state: Check::None,
            enabled: true,
            key_equiv: None,
            submenu: None,
            cmd: None,
        }
    }
    fn sub(mut self, subtitle: impl Into<String>) -> Row {
        self.subtitle = Some(subtitle.into());
        self
    }
    fn image(mut self, image: Option<Image>) -> Row {
        self.image = image;
        self
    }
    fn warning(self) -> Row {
        self.image(Some(Image::Warning))
    }
    fn check(mut self, on: bool) -> Row {
        self.state = if on { Check::On } else { Check::Off };
        self
    }
    fn enabled(mut self, enabled: bool) -> Row {
        self.enabled = enabled;
        self
    }
    fn cmd(mut self, cmd: Cmd) -> Row {
        self.cmd = Some(cmd);
        self
    }
    fn submenu(mut self, items: Vec<Item>) -> Row {
        self.submenu = Some(items);
        self
    }
    /// While writes are blocked, a row that writes the file is disabled and says why.
    fn writes(self, blocked: bool) -> Row {
        if blocked {
            self.sub(s::FIX_SETTINGS).enabled(false)
        } else {
            self
        }
    }
    fn item(self) -> Item {
        Item::Row {
            id: ItemId(self.id),
            title: self.title,
            subtitle: self.subtitle,
            image: self.image,
            state: self.state,
            enabled: self.enabled,
            key_equiv: self.key_equiv,
            submenu: self.submenu,
            cmd: self.cmd,
        }
    }
}

#[must_use]
pub fn view(m: &Model, now: Now) -> View {
    let header = header(m);
    let problems = problem_rows(m);
    let badge = problems.iter().filter_map(|(_, badge)| *badge).max();

    let mut groups: Vec<Vec<Item>> = Vec::new();
    let mut top = vec![Item::Header(header.to_owned())];
    top.extend(problems.into_iter().map(|(item, _)| item));
    top.extend(info_rows(m));
    groups.push(top);
    groups.push(session_rows(m, now));
    groups.push(option_rows(m));
    groups.push(other_rows(m, now));
    groups.push(program_rows(m, now));
    groups.push(app_rows(m));
    groups.push(footer_rows(m));
    let mut menu = Vec::new();
    for group in groups.into_iter().filter(|g| !g.is_empty()) {
        if !menu.is_empty() {
            menu.push(Item::Separator);
        }
        menu.extend(group);
    }
    let Button {
        icon,
        title,
        tooltip,
    } = button_of(m, now, header, badge);
    View {
        icon,
        title,
        tooltip,
        menu,
    }
}

/// The status item of [`view`] without the menu.
#[must_use]
pub fn button(m: &Model, now: Now) -> Button {
    let badge = problem_rows(m).iter().filter_map(|(_, badge)| *badge).max();
    button_of(m, now, header(m), badge)
}

fn button_of(m: &Model, now: Now, header: &str, badge: Option<Badge>) -> Button {
    let mut tooltip = fill(
        if badge.is_some() {
            s::TOOLTIP_BADGED
        } else {
            s::TOOLTIP
        },
        &[("header", header)],
    );
    if let Some(hint) = click_hint(m) {
        tooltip.push_str(". ");
        tooltip.push_str(hint);
    }
    Button {
        icon: Icon {
            awake: super::awake(m),
            session: m.session.is_some(),
            badge,
        },
        title: countdown(m, now),
        tooltip,
    }
}

/// What a left click on the icon does, as the tooltip says it: the same rule as the reducer's
/// `left_click`. `None` while the left click opens the menu.
fn click_hint(m: &Model) -> Option<&'static str> {
    let o = m.config.options;
    if o.left_click_opens_menu {
        return None;
    }
    let programs =
        o.click_stops_programs && m.holds.keys().any(|k| matches!(k, HoldKey::Program(_)));
    Some(match (m.session.is_some(), programs) {
        (true, true) => s::CLICK_STOP_ALL,
        (true, false) => s::CLICK_STOP,
        (false, true) => s::CLICK_STOP_PROGRAMS,
        (false, false) => s::CLICK_START,
    })
}

/// The status header, first match wins.
pub(super) fn header(m: &Model) -> &'static str {
    let active = m.holds.values().any(|h| h.state == HoldState::Active);
    let paused = m
        .holds
        .values()
        .any(|h| matches!(h.state, HoldState::Paused(_)));
    let sys = m.sys;
    let session = m.session.is_some();
    if paused && !active {
        s::HEADER_PAUSED
    } else if sys.sleep_disabled && active && session {
        s::HEADER_SESSION_LID
    } else if sys.sleep_disabled && active {
        s::HEADER_PROGRAMS_LID
    } else if super::stranded(m) {
        s::HEADER_STRANDED
    } else if sys.sleep_disabled && sys.owned {
        s::HEADER_CAFF
    } else if sys.sleep_disabled {
        s::HEADER_OUTSIDE
    } else if session && m.config.options.plugged_in_only && !sys.on_ac {
        s::HEADER_BATTERY
    } else if session {
        s::HEADER_SESSION
    } else {
        s::HEADER_OFF
    }
}

/// The ⚠ rows in menu order, each with the dot it puts on the icon, if any.
fn problem_rows(m: &Model) -> Vec<(Item, Option<Badge>)> {
    use Badge::{Alert, Attention};
    let mut rows = Vec::new();
    let open = || Cmd::OpenSettingsFile;
    match &m.config_problem {
        Some(ConfigProblem::Syntax(syntax)) => {
            let sub = match syntax.line {
                Some(line) => fill(
                    s::SETTINGS_SYNTAX_LINE,
                    &[("line", &line.to_string()), ("msg", &syntax.msg)],
                ),
                None => fill(s::SETTINGS_SYNTAX_NO_LINE, &[("msg", &syntax.msg)]),
            };
            let row = Row::new("problem.settings", s::SETTINGS_SYNTAX)
                .warning()
                .sub(sub)
                .cmd(open());
            rows.push((row.item(), Some(Alert)));
        }
        Some(ConfigProblem::Values {
            warnings,
            unknown_keys,
        }) => {
            if !warnings.is_empty() {
                let items: Vec<String> = warnings
                    .iter()
                    .map(|w| {
                        fill(
                            s::SETTINGS_VALUE_ITEM,
                            &[("key", &w.key), ("error", &w.error)],
                        )
                    })
                    .collect();
                let (title, sub) = if warnings.len() == 1 {
                    (s::SETTINGS_VALUE, s::SETTINGS_VALUE_ONE)
                } else {
                    (s::SETTINGS_VALUES, s::SETTINGS_VALUE_MANY)
                };
                let row = Row::new("problem.values", title)
                    .warning()
                    .sub(fill(sub, &[("items", &items.join("; "))]))
                    .cmd(open());
                rows.push((row.item(), Some(Attention)));
            }
            if !unknown_keys.is_empty() {
                let row = Row::new("problem.unknown", s::SETTINGS_UNKNOWN)
                    .warning()
                    .sub(fill(
                        s::SETTINGS_UNKNOWN_SUB,
                        &[("keys", &unknown_keys.join(", "))],
                    ))
                    .cmd(open());
                rows.push((row.item(), None));
            }
        }
        None => {}
    }
    let active = m.holds.values().any(|h| h.state == HoldState::Active);
    if m.sys.sleep_disabled && !m.sys.owned && !active {
        let row = Row::new("problem.outside", s::OUTSIDE)
            .warning()
            .sub(s::OUTSIDE_SUB)
            .cmd(Cmd::CopyUndoSleepOff);
        rows.push((row.item(), Some(Alert)));
    }
    if super::stranded(m) {
        let row = Row::new("problem.stranded", s::STRANDED)
            .warning()
            .sub(s::STRANDED_SUB)
            .cmd(Cmd::RetryHelper);
        rows.push((row.item(), Some(Alert)));
    }
    if lid_requested(m) {
        if let Some(row) = helper_row(m) {
            rows.push((row.item(), Some(Attention)));
            if m.verdict == Some(Verdict::NotRunning) {
                let again = Row::new("problem.helper.again", s::CHECK_AGAIN).cmd(Cmd::RetryHelper);
                rows.push((again.item(), None));
            }
        }
        for row in limit_rows(m) {
            rows.push((row.item(), Some(Attention)));
        }
    }
    for e in &m.errors {
        rows.push((error_row(e).item(), Some(Alert)));
    }
    rows
}

/// Disabled rows of live facts, each only while it bears on what the tray keeps awake: the
/// battery against its floor while Lid-Closed Mode runs on battery, heat at macOS's heavy level
/// or above while the Mac is kept awake, and your session's screen kinds dropped while the closed
/// lid would sleep the Mac. They read from the poll that power-source, heat and lid notifications
/// already start; none of them polls.
fn info_rows(m: &Model) -> Vec<Item> {
    let sys = m.sys;
    let lid_active = m.holds.values().any(|h| h.state == HoldState::Active);
    let mut rows = Vec::new();
    if let Some(percent) = sys.battery
        && lid_active
        && !sys.on_ac
    {
        let percent = percent.to_string();
        let title = match m.config.lid_closed.battery_floor {
            Floor::Percent(floor) => fill(
                s::INFO_BATTERY,
                &[("percent", &percent), ("floor", &floor.to_string())],
            ),
            Floor::Off => fill(s::INFO_BATTERY_NO_FLOOR, &[("percent", &percent)]),
        };
        rows.push(Row::new("info.battery", title).enabled(false).item());
    }
    let paused_hot = m
        .holds
        .values()
        .any(|h| h.state == HoldState::Paused(Limit::Thermal));
    if sys.thermal.is_some_and(|t| t >= ThermalLevel::Heavy) && awake(m) && !paused_hot {
        let mut row = Row::new("info.hot", s::INFO_HOT).warning().enabled(false);
        if lid_active && m.config.lid_closed.sleep_when_hot {
            row = row.sub(s::INFO_HOT_SUB);
        }
        rows.push(row.item());
    }
    let o = m.config.options;
    if m.session.is_some()
        && (o.screen_on || o.screen_unlocked)
        && sys.lid_closed
        && sys.clamshell_causes_sleep
    {
        let row = Row::new("info.screen-paused", s::INFO_SCREEN_PAUSED);
        rows.push(row.enabled(false).item());
    }
    rows
}

/// The helper row when the helper is not usable: install, update or retry, or a disabled row for
/// a user who is not an admin.
fn helper_row(m: &Model) -> Option<Row> {
    let row = match m.verdict? {
        Verdict::NotInstalled => Row::new("problem.helper", s::INSTALL_HELPER)
            .sub(s::INSTALL_HELPER_SUB)
            .cmd(Cmd::InstallHelper),
        Verdict::Incompatible => Row::new("problem.helper", s::UPDATE_HELPER)
            .sub(s::INCOMPATIBLE_SUB)
            .cmd(Cmd::InstallHelper),
        Verdict::Stale => Row::new("problem.helper", s::UPDATE_HELPER)
            .sub(s::STALE_SUB)
            .cmd(Cmd::InstallHelper),
        Verdict::NotRunning => Row::new("problem.helper", s::NOT_RUNNING)
            .sub(s::NOT_RUNNING_SUB)
            .cmd(Cmd::OpenLoginItems),
        Verdict::NotAdmin => Row::new("problem.helper", s::NOT_ADMIN).enabled(false),
        Verdict::Current | Verdict::Unknown => return None,
    };
    let row = if m.installing && row.cmd == Some(Cmd::InstallHelper) {
        Row {
            title: s::INSTALLING.to_owned(),
            cmd: None,
            ..row
        }
        .enabled(false)
    } else {
        row
    };
    Some(row.warning())
}

/// The limit rows: Resume while the latch is set, else one disabled row per kind of pause.
fn limit_rows(m: &Model) -> Vec<Row> {
    let resume = |sub: String| {
        Row::new("problem.limit", s::RESUME)
            .warning()
            .sub(sub)
            .cmd(Cmd::ResumeLidClosed)
    };
    if let Some(reason) = &m.stopped {
        let sub = match reason {
            StopReason::Battery => match m.config.lid_closed.battery_floor {
                Floor::Percent(p) => fill(s::STOPPED_BATTERY_SUB, &[("floor", &p.to_string())]),
                // The latch is from before the floor was turned off.
                Floor::Off => s::STOPPED_BATTERY_OFF_SUB.to_owned(),
            },
            StopReason::Thermal => s::STOPPED_THERMAL_SUB.to_owned(),
            StopReason::Override => s::STOPPED_OVERRIDE_SUB.to_owned(),
            StopReason::Error(token) => fill(s::STOPPED_ERROR_SUB, &[("error", token)]),
            StopReason::Unsupported => s::STOPPED_UNSUPPORTED_SUB.to_owned(),
        };
        return vec![resume(sub)];
    }
    let paused = |l: Limit| m.holds.values().any(|h| h.state == HoldState::Paused(l));
    let mut rows = Vec::new();
    if paused(Limit::Battery) {
        let row = Row::new("problem.paused-battery", s::PAUSED_BATTERY);
        rows.push(row.sub(match super::battery_resume_at(m) {
            Some(at) => fill(s::PAUSED_BATTERY_SUB, &[("resume", &at.to_string())]),
            None => s::PAUSED_BATTERY_SUB_AC.to_owned(),
        }));
    }
    if paused(Limit::Thermal) {
        let row = Row::new("problem.paused-thermal", s::PAUSED_THERMAL);
        rows.push(row.sub(s::PAUSED_THERMAL_SUB));
    }
    rows.into_iter()
        .map(|r| r.warning().enabled(false))
        .collect()
}

fn error_row(e: &UiError) -> Row {
    let (id, title, sub) = match e.kind {
        ErrorKind::Local(kind) => {
            let title = match kind {
                Kind::IdleDisplaySleep => s::ERROR_SCREEN_ON,
                Kind::UserActive => s::ERROR_UNLOCKED,
                Kind::DiskIdle => s::ERROR_DISKS,
                _ => s::ERROR_AWAKE,
            };
            let id = format!("error.local.{}", kind.iokit_type());
            (id, title, fill(s::ERROR_LOCAL_SUB, &[("error", &e.detail)]))
        }
        ErrorKind::Install => (
            "error.install".to_owned(),
            s::ERROR_INSTALL,
            e.detail.clone(),
        ),
        ErrorKind::Uninstall => (
            "error.uninstall".to_owned(),
            s::ERROR_UNINSTALL,
            e.detail.clone(),
        ),
        ErrorKind::LoginItem => (
            "error.login-item".to_owned(),
            s::ERROR_LOGIN_ITEM,
            e.detail.clone(),
        ),
        ErrorKind::ConfigWrite => (
            "error.config-write".to_owned(),
            s::ERROR_CONFIG_WRITE,
            fill(s::ERROR_CONFIG_WRITE_SUB, &[("error", &e.detail)]),
        ),
    };
    Row::new(id, title)
        .warning()
        .sub(sub)
        .cmd(Cmd::DismissError(e.kind))
}

fn session_rows(m: &Model, now: Now) -> Vec<Item> {
    let Some(session) = m.session else {
        return vec![
            Row::new("session", s::KEEP_AWAKE)
                .sub(s::UNTIL_YOU_STOP)
                .cmd(Cmd::StartFor(None))
                .item(),
            Row::new("session.time", s::KEEP_AWAKE_FOR)
                .submenu(time_rows(m, false))
                .item(),
        ];
    };
    let sub = match session.deadline {
        Some(d) => fill(
            s::LEFT_UNTIL,
            &[
                ("duration", &remaining_text(d.cont.saturating_sub(now.cont))),
                ("time", &clock_time(m, d.wall, now)),
            ],
        ),
        None => fill(
            s::ON_SINCE,
            &[("time", &clock_time(m, session.started_wall, now))],
        ),
    };
    vec![
        Row::new("session", s::STOP).sub(sub).cmd(Cmd::Stop).item(),
        Row::new("session.time", s::CHANGE_TIME)
            .submenu(time_rows(m, true))
            .item(),
    ]
}

/// Keep Awake For ▸ when off, Change Time ▸ when on.
fn time_rows(m: &Model, on: bool) -> Vec<Item> {
    let cmd = |len: Option<Duration>| {
        if on {
            Cmd::ChangeTime(len)
        } else {
            Cmd::StartFor(len)
        }
    };
    let mut rows = Vec::new();
    if on && m.session.is_some_and(|s| s.deadline.is_some()) {
        rows.push(
            Row::new("time.until-stopped", s::UNTIL_STOPPED)
                .cmd(cmd(None))
                .item(),
        );
    }
    for (len, title) in PRESETS {
        let id = format!("time.{}s", len.as_secs());
        rows.push(Row::new(id, title).cmd(cmd(Some(len))).item());
    }
    rows.push(Item::Separator);
    for text in &m.config.recent {
        if let Some(Ok(secs)) = duration::parse_parts(text) {
            let row = Row::new(format!("time.recent.{text}"), text.as_str());
            rows.push(row.cmd(cmd(Some(Duration::from_secs(secs)))).item());
        }
    }
    rows.push(
        Row::new("time.custom", s::CUSTOM)
            .cmd(Cmd::OpenCustom)
            .item(),
    );
    rows
}

fn option_rows(m: &Model) -> Vec<Item> {
    let blocked = m.writes_blocked;
    let o = m.config.options;
    let option = |opt: Opt, title: &str| {
        Row::new(format!("option.{}", opt.key()), title)
            .check(o.get(opt))
            .cmd(Cmd::SetOption(opt, !o.get(opt)))
    };
    let mut lid = option(Opt::LidClosed, s::LID_CLOSED);
    if m.verdict.is_some() && !usable(m.verdict) {
        lid = lid.sub(s::NEEDS_HELPER);
    }
    let more = vec![
        option(Opt::ScreenUnlocked, s::SCREEN_UNLOCKED)
            .sub(s::SCREEN_UNLOCKED_SUB)
            .writes(blocked)
            .item(),
        option(Opt::PluggedInOnly, s::PLUGGED_IN_ONLY)
            .sub(s::PLUGGED_IN_ONLY_SUB)
            .writes(blocked)
            .item(),
        option(Opt::Disks, s::DISKS)
            .sub(s::DISKS_SUB)
            .writes(blocked)
            .item(),
        Item::Separator,
        Row::new("open-settings", s::OPEN_SETTINGS)
            .cmd(Cmd::OpenSettingsFile)
            .item(),
    ];
    let mut more = more;
    if installed(m.verdict) || m.uninstalling {
        let row = if m.uninstalling {
            Row::new("uninstall-helper", s::UNINSTALLING).enabled(false)
        } else {
            Row::new("uninstall-helper", s::UNINSTALL_HELPER)
                .sub(s::UNINSTALL_HELPER_SUB)
                .cmd(Cmd::UninstallHelper)
                .enabled(!m.installing)
        };
        more.push(row.item());
    }
    vec![
        option(Opt::ScreenOn, s::SCREEN_ON).writes(blocked).item(),
        lid.writes(blocked).item(),
        Row::new("safety", s::LID_SAFETY)
            .submenu(safety_rows(m))
            .item(),
        Row::new("more", s::MORE_OPTIONS).submenu(more).item(),
    ]
}

/// The battery floors offered as rows; any other value the file holds gets a row of its own.
const FLOOR_PRESETS: [u8; 4] = [10, 15, 20, 30];

/// Lid-Closed Safety ▸: the `[lid_closed]` limits every Lid-Closed Mode hold carries, from the
/// menu bar and from `caff -e` alike.
fn safety_rows(m: &Model) -> Vec<Item> {
    let blocked = m.writes_blocked;
    let limits = m.config.lid_closed;
    let floor = |id: String, title: String, value: Floor| {
        Row::new(id, title)
            .check(limits.battery_floor == value)
            .cmd(Cmd::SetBatteryFloor(value))
            .writes(blocked)
            .item()
    };
    let mut rows = vec![
        Item::Header(s::BATTERY_FLOOR.to_owned()),
        floor(
            "safety.floor.off".to_owned(),
            s::FLOOR_OFF.to_owned(),
            Floor::Off,
        ),
    ];
    let mut percents = FLOOR_PRESETS.to_vec();
    if let Floor::Percent(p) = limits.battery_floor
        && !percents.contains(&p)
    {
        percents.push(p);
        percents.sort_unstable();
    }
    for p in percents {
        let title = fill(s::FLOOR_PERCENT, &[("percent", &p.to_string())]);
        rows.push(floor(format!("safety.floor.{p}"), title, Floor::Percent(p)));
    }
    rows.push(
        Row::new("safety.floor.custom", s::FLOOR_CUSTOM)
            .cmd(Cmd::OpenFloorCustom)
            .writes(blocked)
            .item(),
    );
    rows.push(Item::Separator);
    rows.push(
        Row::new("safety.hot", s::SLEEP_WHEN_HOT)
            .sub(s::SLEEP_WHEN_HOT_SUB)
            .check(limits.sleep_when_hot)
            .cmd(Cmd::SetSleepWhenHot(!limits.sleep_when_hot))
            .writes(blocked)
            .item(),
    );
    rows.push(
        Row::new("safety.resume", s::AUTO_RESUME)
            .sub(s::AUTO_RESUME_SUB)
            .check(limits.resume)
            .cmd(Cmd::SetResume(!limits.resume))
            .writes(blocked)
            .item(),
    );
    rows
}

/// The most rows of one list (programs, Also Keeping Awake) shown in the menu itself; the rest
/// go under `N More ▸`.
pub const PROGRAM_ROWS: usize = 8;

/// The first [`PROGRAM_ROWS`] rows, then the rest in a `N More ▸` submenu with the row id `id`,
/// so a busy Mac does not make the menu taller than the screen.
fn capped(mut items: Vec<Item>, id: &str) -> Vec<Item> {
    if items.len() <= PROGRAM_ROWS + 1 {
        return items;
    }
    let rest = items.split_off(PROGRAM_ROWS);
    let title = fill(s::MORE_PROGRAMS, &[("count", &rest.len().to_string())]);
    items.push(Row::new(id, title).submenu(rest).item());
    items
}

/// Also Keeping Awake: `caff`'s keep-awakes outside the tray, a detached session with its Stop
/// Session row, a `caff -e` run in a terminal as information.
fn other_rows(m: &Model, now: Now) -> Vec<Item> {
    if m.others.is_empty() {
        return Vec::new();
    }
    let mut rows = Vec::new();
    let wall = now.wall.unix_secs();
    for o in &m.others {
        let pid = o.pid.to_string();
        let mut sub = match o.ends {
            Some(ends) if ends > wall => {
                let left = Duration::from_secs(u64::try_from(ends - wall).unwrap_or(0));
                fill(
                    s::OTHER_LEFT,
                    &[("pid", &pid), ("duration", &remaining_text(left))],
                )
            }
            Some(_) => fill(s::OTHER_ENDING, &[("pid", &pid)]),
            None => fill(s::OTHER_UNTIL_STOPPED, &[("pid", &pid)]),
        };
        if o.lid_closed {
            sub = fill(s::OTHER_LID, &[("text", &sub)]);
        }
        let row = match &o.session {
            Some(r) => Row::new(format!("other.session.{}", r.id), o.name.as_str())
                .sub(sub)
                .submenu(vec![
                    Row::new(format!("other.session.{}.stop", r.id), s::STOP_SESSION)
                        .cmd(Cmd::StopSession(r.id))
                        .item(),
                ]),
            None => Row::new(format!("other.pid.{pid}"), o.name.as_str())
                .sub(sub)
                .enabled(false),
        };
        rows.push(row.item());
    }
    let mut out = vec![Item::Header(s::OTHERS.to_owned())];
    out.extend(capped(rows, "other.more"));
    out
}

/// What a program row says, first match wins.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Status {
    Ignored(Ignore),
    Releasing,
    Stopped(StopReason),
    Paused(Limit),
    Reconnecting,
    Connecting,
    Active,
    Helper(Verdict),
    Waiting,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ignore {
    ThisTime,
    Until(i64),
    Always,
}

fn ignore_of(m: &Model, key: &ProgramKey, now: Now) -> Option<Ignore> {
    match rule_for(m, key, now).map(|r| r.until) {
        Some(Until::Always) => Some(Ignore::Always),
        Some(Until::At(t)) => Some(Ignore::Until(t)),
        None => m.this_time.contains(key).then_some(Ignore::ThisTime),
    }
}

fn status(m: &Model, p: &Program, now: Now) -> Status {
    if let Some(ignore) = ignore_of(m, &p.key, now) {
        return Status::Ignored(ignore);
    }
    if !p.seen_last_poll {
        return Status::Releasing;
    }
    if let Some(reason) = &m.stopped {
        return Status::Stopped(reason.clone());
    }
    match m
        .holds
        .get(&HoldKey::Program(p.key.clone()))
        .map(|h| h.state)
    {
        Some(HoldState::Paused(l)) => Status::Paused(l),
        Some(HoldState::Reconnecting) => Status::Reconnecting,
        Some(HoldState::Connecting) => Status::Connecting,
        Some(HoldState::Active) => Status::Active,
        None => match m.verdict {
            Some(v) if !usable(Some(v)) => Status::Helper(v),
            _ => Status::Waiting,
        },
    }
}

/// held → releasing → paused or stopped → needs helper → ignored.
fn group(status: &Status) -> u8 {
    match status {
        Status::Active | Status::Connecting | Status::Reconnecting | Status::Waiting => 0,
        Status::Releasing => 1,
        Status::Paused(_) | Status::Stopped(_) => 2,
        Status::Helper(_) => 3,
        Status::Ignored(_) => 4,
    }
}

fn status_text(m: &Model, status: &Status, p: &Program, now: Now) -> String {
    match status {
        Status::Ignored(i) => ignore_text(m, *i, now),
        Status::Releasing => s::RELEASING.to_owned(),
        Status::Stopped(StopReason::Battery) => s::STOPPED_BATTERY.to_owned(),
        Status::Stopped(StopReason::Thermal) => s::STOPPED_THERMAL.to_owned(),
        Status::Stopped(StopReason::Override) => s::STOPPED_OVERRIDE.to_owned(),
        Status::Stopped(StopReason::Error(_)) => s::STOPPED_ERROR.to_owned(),
        Status::Stopped(StopReason::Unsupported) => s::STOPPED_UNSUPPORTED.to_owned(),
        Status::Paused(Limit::Battery) => s::PAUSED_BATTERY_ROW.to_owned(),
        Status::Paused(Limit::Thermal) => s::PAUSED_THERMAL_ROW.to_owned(),
        Status::Reconnecting => s::RECONNECTING.to_owned(),
        Status::Connecting => s::CONNECTING.to_owned(),
        Status::Active => fill(
            s::RUNNING,
            &[(
                "duration",
                &elapsed_text(now.cont.saturating_sub(p.episode_start)),
            )],
        ),
        Status::Helper(Verdict::NotRunning) => s::WAITING_FOR_HELPER.to_owned(),
        Status::Helper(Verdict::NotAdmin) => s::NEEDS_ADMIN_ROW.to_owned(),
        Status::Helper(_) => s::NEEDS_HELPER_ROW.to_owned(),
        Status::Waiting => s::WAITING.to_owned(),
    }
}

fn ignore_text(m: &Model, i: Ignore, now: Now) -> String {
    match i {
        Ignore::ThisTime => s::IGNORED_THIS_TIME.to_owned(),
        Ignore::Until(t) => fill(
            s::IGNORED_UNTIL,
            &[("time", &clock_time(m, Timestamp::from_unix_secs(t), now))],
        ),
        Ignore::Always => s::IGNORED_ALWAYS.to_owned(),
    }
}

fn app_image(key: &ProgramKey, bundle_path: Option<&PathBuf>) -> Option<Image> {
    match bundle_path {
        Some(path) => Some(Image::App(path.clone())),
        None => key
            .as_str()
            .strip_prefix("app:")
            .map(|id| Image::AppId(id.to_owned())),
    }
}

fn program_rows(m: &Model, now: Now) -> Vec<Item> {
    let blocked = m.writes_blocked;
    let watch = m.config.watch.enabled;
    let mut rows = vec![
        Item::Header(s::PROGRAMS.to_owned()),
        Row::new("programs.watch", s::WATCH)
            .check(watch)
            .sub(s::WATCH_SUB)
            .cmd(Cmd::SetWatch(!watch))
            .writes(blocked)
            .item(),
    ];
    let mut listed: Vec<(&Program, Status)> = m
        .programs
        .values()
        .map(|p| (p, status(m, p, now)))
        .collect();
    listed.sort_by_key(|(p, st)| (group(st), p.episode_start, p.key.clone()));
    let mut program_items = Vec::new();
    for (p, st) in listed {
        let key = &p.key;
        let submenu = match &st {
            Status::Ignored(i) => {
                // Only a This Time ignore ends without writing the file.
                let again = Row::new(format!("program.{key}.again"), s::RUN_AGAIN)
                    .cmd(Cmd::Unignore(key.clone()));
                let mut items = vec![again.writes(blocked && *i != Ignore::ThisTime).item()];
                if *i != Ignore::Always {
                    let row = Row::new(format!("program.{key}.always-ignore"), s::ALWAYS_IGNORE)
                        .cmd(Cmd::Ignore(key.clone(), IgnoreFor::Always));
                    items.push(row.writes(blocked).item());
                }
                items
            }
            _ => ignore_choices(key, blocked),
        };
        let row = Row::new(format!("program.{key}"), p.name.as_str())
            .image(app_image(key, p.bundle_path.as_ref()))
            .sub(status_text(m, &st, p, now))
            .submenu(submenu);
        program_items.push(row.item());
    }
    if !watch {
        for p in &m.preventing {
            let row = Row::new(format!("preventing.{}", p.key), p.name.as_str())
                .image(app_image(&p.key, p.bundle_path.as_ref()))
                .sub(s::PREVENTING_SUB)
                .enabled(false);
            program_items.push(row.item());
        }
    }
    rows.extend(capped(program_items, "programs.more"));
    let ignored_rows = ignored_programs(m, now);
    if !ignored_rows.is_empty() {
        let mut submenu = vec![Item::Header(s::IGNORED_PROGRAMS_HEADER.to_owned())];
        submenu.extend(ignored_rows);
        rows.push(
            Row::new("ignored", s::IGNORED_PROGRAMS)
                .submenu(submenu)
                .item(),
        );
    }
    rows
}

fn ignore_choices(key: &ProgramKey, blocked: bool) -> Vec<Item> {
    let mut items = vec![
        Item::Header(s::IGNORE_HEADER.to_owned()),
        Row::new(format!("program.{key}.this-time"), s::THIS_TIME)
            .cmd(Cmd::Ignore(key.clone(), IgnoreFor::ThisTime))
            .item(),
    ];
    for (len, title) in IGNORE_FOR {
        let row = Row::new(format!("program.{key}.for-{}s", len.as_secs()), title)
            .cmd(Cmd::Ignore(key.clone(), IgnoreFor::For(len)));
        items.push(row.writes(blocked).item());
    }
    let row = Row::new(format!("program.{key}.always"), s::ALWAYS)
        .cmd(Cmd::Ignore(key.clone(), IgnoreFor::Always));
    items.push(row.writes(blocked).item());
    items
}

/// Rules that apply now for programs not asserting now.
fn ignored_programs(m: &Model, now: Now) -> Vec<Item> {
    let mut keys: Vec<&ProgramKey> = m
        .config
        .ignore
        .iter()
        .map(|r| &r.program)
        .filter(|k| !m.programs.contains_key(*k) && ignored(m, k, now))
        .collect();
    keys.dedup();
    let mut seen = std::collections::BTreeSet::new();
    keys.retain(|k| seen.insert(*k));
    keys.into_iter()
        .filter_map(|k| {
            let i = ignore_of(m, k, now)?;
            let row = Row::new(format!("ignored.{k}"), super::display_name(m, k))
                .image(app_image(k, None))
                .sub(ignore_text(m, i, now))
                .cmd(Cmd::Unignore(k.clone()))
                // Every row here is a rule's, which only a write ends.
                .enabled(!m.writes_blocked);
            Some(row.item())
        })
        .collect()
}

/// Start at Login and how a left click on the icon behaves.
fn app_rows(m: &Model) -> Vec<Item> {
    let blocked = m.writes_blocked;
    let o = m.config.options;
    let option = |opt: Opt, title: &str| {
        Row::new(format!("option.{}", opt.key()), title)
            .check(o.get(opt))
            .cmd(Cmd::SetOption(opt, !o.get(opt)))
    };
    let mut rows = Vec::new();
    if m.show_login_item {
        rows.push(
            Row::new("login-item", s::LOGIN_ITEM)
                .check(m.login_item)
                .cmd(Cmd::SetLoginItem(!m.login_item))
                .item(),
        );
    }
    rows.push(
        option(Opt::LeftClickOpensMenu, s::LEFT_CLICK_MENU)
            .writes(blocked)
            .item(),
    );
    // Only App Watcher's programs are stopped by it: shown while the watcher is on, or while it
    // is ticked, so it can be unticked.
    if m.config.watch.enabled || o.click_stops_programs {
        let stops = option(Opt::ClickStopsPrograms, s::CLICK_STOPS_PROGRAMS);
        let stops = if o.left_click_opens_menu {
            stops.sub(s::CLICK_OPENS_MENU_SUB).enabled(false)
        } else {
            stops.sub(s::CLICK_STOPS_PROGRAMS_SUB).writes(blocked)
        };
        rows.push(stops.item());
    }
    rows
}

fn footer_rows(m: &Model) -> Vec<Item> {
    let mut rows = Vec::new();
    rows.push(
        Row::new(
            "about",
            fill(s::ABOUT, &[("version", env!("CARGO_PKG_VERSION"))]),
        )
        .cmd(Cmd::OpenAbout)
        .item(),
    );
    let held = m.session.is_some() || !m.local.held.is_empty() || !m.holds.is_empty();
    let mut quit = Row::new("quit", s::QUIT).cmd(Cmd::Quit);
    quit.key_equiv = Some(KeyEquiv('q'));
    if held {
        quit = quit.sub(s::QUIT_SUB);
    }
    rows.push(quit.item());
    rows
}

/// The countdown beside the icon: remaining minutes rounded up, never `0m`.
fn countdown(m: &Model, now: Now) -> String {
    let Some(d) = m.session.and_then(|s| s.deadline) else {
        return String::new();
    };
    let minutes = ceil_minutes(d.cont.saturating_sub(now.cont)).max(1);
    let (h, mm) = (minutes / 60, minutes % 60);
    let (h, mm) = (h.to_string(), mm.to_string());
    let args = [("h", h.as_str()), ("m", mm.as_str())];
    match (h.as_str(), mm.as_str()) {
        ("0", _) => fill(s::COUNTDOWN_MINUTES, &args),
        (_, "0") => fill(s::COUNTDOWN_HOURS, &args),
        _ => fill(s::COUNTDOWN_HOURS_MINUTES, &args),
    }
}

fn ceil_minutes(d: Duration) -> u64 {
    let nanos = d.as_nanos();
    let minute = 60_000_000_000_u128;
    u64::try_from(nanos.div_ceil(minute)).unwrap_or(u64::MAX)
}

/// `{duration}` for remaining time: rounds up, at least `1 min`.
fn remaining_text(d: Duration) -> String {
    duration_text(ceil_minutes(d).max(1))
}

/// `{duration}` for elapsed time: rounds down, at least `1 min`.
fn elapsed_text(d: Duration) -> String {
    duration_text((d.as_secs() / 60).max(1))
}

fn duration_text(minutes: u64) -> String {
    let (h, m) = ((minutes / 60).to_string(), (minutes % 60).to_string());
    let args = [("h", h.as_str()), ("m", m.as_str())];
    if minutes < 60 {
        fill(s::MINUTES, &args)
    } else if minutes.is_multiple_of(60) {
        fill(s::HOURS, &args)
    } else {
        fill(s::HOURS_MINUTES, &args)
    }
}

/// `{time}`: local `HH:MM` (or `h:mm AM` on the 12-hour clock) in the model's zone, with the offset at `t` (so a time across
/// a daylight-saving change reads as the clock will), and `tomorrow` or `yesterday` past
/// midnight.
pub(super) fn clock_time(m: &Model, t: Timestamp, now: Now) -> String {
    local_time(t, now.wall, &m.zone, m.clock12)
}

/// [`clock_time`] without a model.
pub(super) fn local_time(t: Timestamp, now: Timestamp, zone: &TimeZone, clock12: bool) -> String {
    let instant =
        |t: Timestamp| jiff::Timestamp::from_second(t.unix_secs()).unwrap_or(jiff::Timestamp::MAX);
    duration::local_time_in(instant(t), instant(now), zone, clock12)
}
