//! The human `caff status` output (unstable by design), with system programs listed
//! only under `-v`, and the minimal styling a terminal gets.

use std::borrow::Cow;
use std::ffi::OsStr;
use std::fmt::Write as _;
use std::path::Path;
use std::time::Duration;

use caffeinate2_sys::kind;

use super::document::{HoldRow, Limits, Report, Row};
use crate::login_item::State;
use crate::settings::Floor;
use crate::watch::Reason;
use caffeinate2_ipc::client::{Limit, Verdict};

/// The text column: two spaces past `Lid-Closed Mode`, the longest label.
const LABEL: usize = 17;

/// The report for a stranded disable: the record is on disk, the helper is unreachable and the
/// setting is on.
pub const STRANDED: &str = "caffeinate2's helper is not running but left sleep disabled. Fix: \
                            caff helper install (restarts it), or sudo pmset -a disablesleep 0.";

/// Bold section labels and dim secondary text, or nothing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Style {
    on: bool,
}

impl Style {
    /// No escapes: JSON, pipes, files.
    pub const PLAIN: Style = Style { on: false };
    /// Bold and dim.
    pub const STYLED: Style = Style { on: true };

    /// Styled only on a terminal (`is_tty`, of the stream written to), with `NO_COLOR` unset or
    /// empty (<https://no-color.org>) and `TERM` not `dumb`.
    #[must_use]
    pub fn detect(is_tty: bool, no_color: Option<&OsStr>, term: Option<&OsStr>) -> Style {
        Style {
            on: is_tty && no_color.is_none_or(OsStr::is_empty) && term.is_none_or(|t| t != "dumb"),
        }
    }

    /// Whether escapes are written.
    #[must_use]
    pub const fn is_on(self) -> bool {
        self.on
    }

    /// `s` in bold.
    #[must_use]
    pub fn bold(self, s: &str) -> Cow<'_, str> {
        self.wrap("\x1b[1m", s)
    }

    /// `s` dimmed.
    #[must_use]
    pub fn dim(self, s: &str) -> Cow<'_, str> {
        self.wrap("\x1b[2m", s)
    }

    fn wrap<'s>(self, on: &str, s: &'s str) -> Cow<'s, str> {
        if self.on && !s.is_empty() {
            Cow::Owned(format!("{on}{s}\x1b[0m"))
        } else {
            Cow::Borrowed(s)
        }
    }
}

/// The text of `caff status`, `home` abbreviated to `~`, unstyled. Without `-v` the list leaves
/// out system programs.
#[must_use]
pub fn render(r: &Report, verbose: bool, home: Option<&Path>) -> String {
    render_styled(r, verbose, home, Style::PLAIN)
}

/// [`render`] in `style`.
#[must_use]
pub fn render_styled(r: &Report, verbose: bool, home: Option<&Path>, style: Style) -> String {
    let mut out = Out {
        text: String::new(),
        style,
    };
    out.line("Sleep", &sleep(r));
    out.line("Power", &power(r));
    out.line("Helper", &helper(r));
    if r.helper.stranded {
        out.line("", STRANDED);
    }
    holds(&mut out, r, verbose);
    out.line("Limits", &limits(&r.limits, r));
    keeping_awake(&mut out, r, verbose);
    out.line("Menu bar", &menu_bar(r, home));
    out.line("Settings", &settings(r, home));
    out.text
}

/// The text being written, and its style.
struct Out {
    text: String,
    style: Style,
}

/// One cell of a table row; dim cells are secondary detail.
struct Cell {
    text: String,
    dim: bool,
}

impl Cell {
    fn main(text: impl Into<String>) -> Cell {
        Cell {
            text: text.into(),
            dim: false,
        }
    }

    fn dim(text: impl Into<String>) -> Cell {
        Cell {
            text: text.into(),
            dim: true,
        }
    }
}

impl Out {
    /// `label` (bold) padded to the text column, then `text`.
    fn line(&mut self, label: &str, text: &str) {
        let pad = LABEL.saturating_sub(label.chars().count());
        let _ = writeln!(self.text, "{}{:pad$}{text}", self.style.bold(label), "");
    }

    /// A label alone on its line, a table below it.
    fn header(&mut self, label: &str) {
        let _ = writeln!(self.text, "{}", self.style.bold(label));
    }

    /// Rows indented by two, columns three apart and as wide as their widest cell, the trailing
    /// empty cells left out, so no line ends in spaces.
    fn table(&mut self, rows: &[Vec<Cell>]) {
        let columns = rows.iter().map(Vec::len).max().unwrap_or(0);
        let widths: Vec<usize> = (0..columns)
            .map(|i| {
                rows.iter()
                    .filter_map(|r| r.get(i))
                    .map(|c| c.text.chars().count())
                    .max()
                    .unwrap_or(0)
            })
            .collect();
        for row in rows {
            let Some(last) = row.iter().rposition(|c| !c.text.is_empty()) else {
                self.text.push('\n');
                continue;
            };
            self.text.push_str("  ");
            for (i, cell) in row.iter().enumerate().take(last + 1) {
                let text = if cell.dim {
                    self.style.dim(&cell.text)
                } else {
                    Cow::Borrowed(cell.text.as_str())
                };
                self.text.push_str(&text);
                if i < last {
                    let pad = widths[i] - cell.text.chars().count() + 3;
                    let _ = write!(self.text, "{:pad$}", "");
                }
            }
            self.text.push('\n');
        }
    }
}

fn kind_label(row: &Row) -> &str {
    row.asserted
        .kind
        .map_or(&row.asserted.type_name, |k| kind::info(k).row_label)
}

/// `s` with its control characters escaped (`\u{1b}`, `\n`): names come from other programs,
/// and must not drive the terminal or start a line of their own.
fn clean(s: &str) -> Cow<'_, str> {
    if !s.chars().any(char::is_control) {
        return Cow::Borrowed(s);
    }
    let mut out = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        if c.is_control() {
            out.extend(c.escape_default());
        } else {
            out.push(c);
        }
    }
    Cow::Owned(out)
}

fn sleep(r: &Report) -> String {
    let prevented: Vec<&str> = kind::STATUS_ORDER
        .into_iter()
        .filter(|&k| r.prevents(k))
        .map(|k| kind::info(k).sleep_label)
        .collect();
    let mut text = if prevented.is_empty() {
        "not prevented".to_owned()
    } else {
        format!("prevented: {}", prevented.join(", "))
    };
    if r.sleep_disabled {
        let lid = if r.lid_closed == Some(true) {
            "lid closed, staying awake"
        } else {
            "stays awake with the lid closed"
        };
        let by = if r.sleep_disabled_by == Some("caffeinate2") {
            "caffeinate2"
        } else {
            "another program"
        };
        let _ = write!(text, "; {lid} (SleepDisabled on, set by {by})");
    } else if r.lid_closed == Some(true) {
        text.push_str("; lid closed");
    }
    text
}

fn power(r: &Report) -> String {
    let source = match r.power {
        None => "power unreadable".to_owned(),
        Some(p) => match (p.on_ac, p.battery_percent) {
            (true, None) => "AC power".to_owned(),
            (true, Some(b)) => format!("AC power, battery {b}%"),
            (false, Some(b)) => format!("battery {b}%"),
            (false, None) => "battery".to_owned(),
        },
    };
    let thermal = r.thermal.map_or("unknown", |t| t.name());
    format!("{source}; thermal {thermal}")
}

fn helper(r: &Report) -> String {
    let h = &r.helper;
    let mut text = match h.state {
        Verdict::Current => "current".to_owned(),
        Verdict::Unknown => "running (build not checked: no helper next to caff)".to_owned(),
        Verdict::Stale => "from another build; update it with: caff helper install".to_owned(),
        Verdict::NotInstalled => "not installed (caff helper install)".to_owned(),
        Verdict::NotRunning => "not running".to_owned(),
        Verdict::NotAdmin => "not available to this account (administrators only)".to_owned(),
        Verdict::Incompatible => {
            "incompatible with this caff; update it with: caff helper install".to_owned()
        }
    };
    if let Some(p) = h.protocol {
        let _ = write!(text, " (protocol {p})");
    }
    if h.unsupported {
        text.push_str(
            "; this macOS cannot turn sleep off for it, so Lid-Closed Mode is unavailable \
             (remove it with: caff helper uninstall)",
        );
    }
    if let Some(e) = &h.error {
        let _ = write!(text, "; last error {}", clean(e));
    }
    text
}

/// The `Lid-Closed Mode` line and, under it, one row per helper hold: its id, name (and program
/// under `-v`), who asked for it and for whom, its state, the time left and its limits.
fn holds(out: &mut Out, r: &Report, verbose: bool) {
    let Some(holds) = &r.helper.holds else {
        out.line("Lid-Closed Mode", "unknown (the helper did not answer)");
        return;
    };
    match holds.len() {
        0 => {
            out.line("Lid-Closed Mode", "none");
            return;
        }
        1 => out.line("Lid-Closed Mode", "1 hold"),
        n => out.line("Lid-Closed Mode", &format!("{n} holds")),
    }
    let rows: Vec<Vec<Cell>> = holds.iter().map(|h| hold_cells(h, verbose)).collect();
    out.table(&rows);
}

fn hold_cells(h: &HoldRow, verbose: bool) -> Vec<Cell> {
    let mut name = clean(&h.name).into_owned();
    if verbose && let Some(program) = &h.program {
        let _ = write!(name, " ({})", clean(program));
    }
    let who = match h.pid {
        Some(pid) if pid != h.client_pid => format!("by pid {} for pid {pid}", h.client_pid),
        _ => format!("by pid {}", h.client_pid),
    };
    let state = match h.paused {
        None => "active",
        Some(Limit::Battery) => "paused: low battery",
        Some(Limit::Thermal) => "paused: too hot",
    };
    let left = h.remaining.map_or_else(String::new, |d| {
        if d.is_zero() {
            "ending".to_owned()
        } else {
            format!("{} left", countdown(d))
        }
    });
    let mut limits = vec![if h.battery_floor == 0 {
        "no floor".to_owned()
    } else {
        format!("floor {}%", h.battery_floor)
    }];
    if h.sleep_when_hot {
        limits.push("sleeps when hot".to_owned());
    }
    if h.resume {
        limits.push("resumes".to_owned());
    }
    vec![
        Cell::main(format!("#{}", h.id)),
        Cell::main(name),
        Cell::dim(who),
        Cell::main(state),
        Cell::main(left),
        Cell::dim(limits.join(", ")),
    ]
}

/// The `Limits` line: what a new Lid-Closed Mode hold gets from `[lid_closed]`, and which values
/// are defaults.
fn limits(l: &Limits, r: &Report) -> String {
    let v = &l.values;
    let mut text = match v.battery_floor {
        Floor::Off => "no battery floor".to_owned(),
        Floor::Percent(p) => format!("battery floor {p}%"),
    };
    text.push_str(if v.sleep_when_hot {
        ", sleep when hot"
    } else {
        ", no heat limit"
    });
    text.push_str(if v.resume {
        ", auto-resume"
    } else {
        ", no auto-resume"
    });
    if !r.config_present {
        text.push_str("; all defaults (no settings file)");
    } else if r.config_error.is_some() {
        text.push_str("; all defaults (the settings file is unusable)");
    } else if !l.defaulted.is_empty() {
        let keys: Vec<String> = l
            .defaulted
            .iter()
            .map(|k| {
                if l.invalid.contains(k) {
                    format!("{k} (bad value)")
                } else {
                    (*k).to_owned()
                }
            })
            .collect();
        let _ = write!(
            text,
            "; default{}: {}",
            if keys.len() == 1 { "" } else { "s" },
            keys.join(", ")
        );
    }
    text
}

fn keeping_awake(out: &mut Out, r: &Report, verbose: bool) {
    let rows: Vec<&Row> = r
        .assertions
        .iter()
        .filter(|row| verbose || !row.system)
        .collect();
    if rows.is_empty() {
        let text = if r.assertions.is_empty() {
            // An empty snapshot can also mean powerd did not answer.
            "powerd reported no assertions"
        } else {
            "nothing but system programs (caff status -v lists everything)"
        };
        out.line("Keeping awake", text);
        return;
    }
    out.header("Keeping awake");
    let mut seen: Vec<Vec<String>> = Vec::new();
    let mut table = Vec::new();
    for row in rows {
        let who = format!("{} (pid {})", clean(&row.program.name), row.program.pid);
        let kind = clean(kind_label(row)).into_owned();
        let mut cells = vec![Cell::main(who), Cell::main(kind)];
        if verbose {
            let age = row
                .age
                .map_or_else(String::new, |d| format!("age {}", age(d)));
            let held = match row.asserted.on_behalf_of_pid {
                Some(pid) => format!("by pid {} for pid {pid}", row.asserted.pid),
                None => format!("by pid {}", row.asserted.pid),
            };
            cells.push(Cell::dim(age));
            cells.push(Cell::dim(held));
        }
        cells.push(Cell::main(coverage(row)));
        // Rows that read the same (one program, several assertions of a kind) show once.
        let key: Vec<String> = cells.iter().map(|c| c.text.clone()).collect();
        if seen.contains(&key) {
            continue;
        }
        seen.push(key);
        table.push(cells);
    }
    out.table(&table);
}

fn coverage(row: &Row) -> &'static str {
    match row.not_covered {
        None => "Lid-Closed Mode",
        // Only idle, display and system sleep assertions get Lid-Closed Mode, by design; other
        // kinds get no note.
        Some(Reason::Kind) => "",
        Some(Reason::System) => "not in Lid-Closed Mode: system program",
        Some(Reason::WatcherOff) => "not in Lid-Closed Mode: App Watcher off",
        Some(Reason::Ignored) => "not in Lid-Closed Mode: ignored by App Watcher",
        Some(Reason::Helper) => "not in Lid-Closed Mode: helper unavailable",
        Some(Reason::Battery) => "not in Lid-Closed Mode: low battery",
        Some(Reason::Thermal) => "not in Lid-Closed Mode: too hot",
        Some(Reason::Unknown) => "not in Lid-Closed Mode",
    }
}

fn menu_bar(r: &Report, home: Option<&Path>) -> String {
    let running = match r.menu_bar_pid {
        Some(pid) => format!("running (pid {pid})"),
        None => "not running".to_owned(),
    };
    let app = r.login_app.as_ref().filter(|a| a.registered);
    let login = match (&r.login_item, app) {
        (State::Broken { program }, _) => {
            format!("login item broken: {} is missing", tilde(program, home))
        }
        (_, Some(app)) if app.starts() => format!("starts at login, {}", app.by()),
        (_, Some(app)) => format!(
            "does not start at login: {}, but not allowed in System Settings",
            app.by()
        ),
        (State::On, None) => "starts at login".to_owned(),
        (State::Off, None) => "does not start at login".to_owned(),
    };
    format!("{running}; {login}")
}

fn settings(r: &Report, home: Option<&Path>) -> String {
    let mut text = tilde(&r.config_path, home);
    if let Some(e) = &r.config_error {
        let _ = write!(
            text,
            " (unusable: {}; Lid-Closed Mode limits use the defaults)",
            clean(e)
        );
    } else if !r.config_present {
        text.push_str(" (not created yet: every setting at its default)");
    } else if !r.config_warnings.is_empty() {
        let bad: Vec<String> = r
            .config_warnings
            .iter()
            .map(|w| match w.line {
                Some(n) => format!("{} (line {n})", clean(&w.key)),
                None => clean(&w.key).into_owned(),
            })
            .collect();
        let _ = write!(text, " (bad values at their defaults: {})", bad.join(", "));
    }
    text
}

fn tilde(p: &Path, home: Option<&Path>) -> String {
    match home.and_then(|h| p.strip_prefix(h).ok()) {
        Some(rest) if !rest.as_os_str().is_empty() => {
            format!("~/{}", clean(&rest.to_string_lossy()))
        }
        _ => clean(&p.to_string_lossy()).into_owned(),
    }
}

/// Time left, rounded up to the unit shown, so it reads `1m` until the last minute starts and
/// never `0s` while any is left: `42s` up to a minute, `25m` up to an hour, then `1h 05m`.
#[must_use]
pub fn countdown(left: Duration) -> String {
    let ms = left.as_millis();
    let secs = ms.div_ceil(1000);
    if secs <= 60 {
        return format!("{secs}s");
    }
    let mins = ms.div_ceil(60_000);
    if mins < 60 {
        format!("{mins}m")
    } else {
        format!("{}h {:02}m", mins / 60, mins % 60)
    }
}

/// How long until [`countdown`] of `left` reads differently as time passes; `None` once nothing
/// is left.
#[must_use]
pub fn until_change(left: Duration) -> Option<Duration> {
    let ms = left.as_millis();
    if ms == 0 {
        return None;
    }
    let secs = ms.div_ceil(1000);
    let next = if secs <= 60 {
        (secs - 1) * 1000
    } else {
        (ms.div_ceil(60_000) - 1) * 60_000
    };
    Some(Duration::from_millis(
        u64::try_from(ms - next).unwrap_or(u64::MAX),
    ))
}

/// Time since, rounded down: `42s`, `25m`, `3h 05m`, `2d 4h`.
#[must_use]
pub fn age(d: Duration) -> String {
    let secs = d.as_secs();
    match secs {
        0..60 => format!("{secs}s"),
        60..3600 => format!("{}m", secs / 60),
        3600..86_400 => format!("{}h {:02}m", secs / 3600, secs % 3600 / 60),
        _ => format!("{}d {}h", secs / 86_400, secs % 86_400 / 3600),
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::time::Duration;

    use super::{Style, age, countdown, until_change};

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn countdown_rounds_up_to_the_unit_shown() {
        assert_eq!(countdown(ms(1)), "1s");
        assert_eq!(countdown(ms(42_000)), "42s");
        assert_eq!(countdown(ms(60_000)), "60s");
        assert_eq!(countdown(ms(60_001)), "2m");
        assert_eq!(countdown(ms(25 * 60_000)), "25m");
        assert_eq!(countdown(ms(59 * 60_000 + 1)), "1h 00m");
        assert_eq!(countdown(ms(90 * 60_000)), "1h 30m");
        assert_eq!(countdown(ms(26 * 3_600_000)), "26h 00m");
    }

    // The next change is when the shown value steps down, never later, so a tick there redraws
    // exactly once per change.
    #[test]
    fn until_change_lands_on_the_next_step() {
        assert_eq!(until_change(Duration::ZERO), None);
        assert_eq!(until_change(ms(1)), Some(ms(1)));
        assert_eq!(until_change(ms(42_300)), Some(ms(300)));
        assert_eq!(until_change(ms(42_000)), Some(ms(1000)));
        // `2m` turns into `60s` at 60 s left.
        assert_eq!(until_change(ms(61_000)), Some(ms(1000)));
        assert_eq!(until_change(ms(25 * 60_000 - 5_000)), Some(ms(55_000)));
        assert_eq!(until_change(ms(90 * 60_000)), Some(ms(60_000)));
        for left in [
            1, 999, 1000, 59_999, 60_000, 60_001, 125_000, 3_600_000, 7_777_777,
        ] {
            let step = until_change(ms(left)).unwrap();
            let before = countdown(ms(left));
            let after = countdown(ms(left).saturating_sub(step));
            assert_ne!(before, after, "{left} ms: changes at the step");
            if step > ms(1) {
                let just_before = countdown(ms(left).saturating_sub(step) + ms(1));
                assert_eq!(before, just_before, "{left} ms: not before the step");
            }
        }
    }

    #[test]
    fn age_rounds_down() {
        assert_eq!(age(ms(999)), "0s");
        assert_eq!(age(ms(59_999)), "59s");
        assert_eq!(age(ms(60_000)), "1m");
        assert_eq!(age(ms(3_599_999)), "59m");
        assert_eq!(age(ms(3_900_000)), "1h 05m");
        assert_eq!(age(ms(86_400_000 + 4 * 3_600_000 + 1)), "1d 4h");
    }

    // Styled only on a terminal, without `NO_COLOR` (an empty one does not count) and with a
    // `TERM` other than `dumb`.
    #[test]
    fn style_gate() {
        let on = |tty, no_color: Option<&str>, term: Option<&str>| {
            Style::detect(tty, no_color.map(OsStr::new), term.map(OsStr::new)).is_on()
        };
        assert!(on(true, None, Some("xterm-256color")));
        assert!(on(true, Some(""), Some("xterm-256color")));
        assert!(on(true, None, None));
        assert!(!on(false, None, Some("xterm-256color")));
        assert!(!on(true, Some("1"), Some("xterm-256color")));
        assert!(!on(true, None, Some("dumb")));
        assert_eq!(Style::PLAIN.bold("x"), "x");
        assert_eq!(Style::STYLED.bold("x"), "\x1b[1mx\x1b[0m");
        assert_eq!(Style::STYLED.dim("x"), "\x1b[2mx\x1b[0m");
        assert_eq!(Style::STYLED.dim(""), "", "nothing to style, no escapes");
    }
}
