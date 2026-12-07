//! The About window's text: what a bug report needs, as plain lines that Copy Diagnostics puts on
//! the pasteboard unchanged.

use std::fmt::Write as _;

use super::view::{clock_time, header};
use super::{HoldKey, HoldState, Model, Now};
use caffeinate2_core::settings::Floor;
use caffeinate2_ipc::proto::BUILD_ID;

/// The project's home page, from the package metadata.
pub const REPOSITORY: &str = env!("CARGO_PKG_REPOSITORY");

/// `caffeinate2 <version>`, the window's headline.
#[must_use]
pub fn about_title() -> String {
    format!("caffeinate2 {}", env!("CARGO_PKG_VERSION"))
}

/// The diagnostics: the headline, then one `Name: value` line per fact. `os` is the system's
/// version string, which only the shell can read.
#[must_use]
pub fn diagnostics(m: &Model, now: Now, os: &str) -> String {
    let mut out = about_title();
    let mut lines = vec![
        ("Build", BUILD_ID.to_owned()),
        ("macOS", os.to_owned()),
        ("Helper", helper_text(m)),
        ("Status", header(m).to_owned()),
        ("Session", session_text(m, now)),
        ("Options", options_text(m)),
        ("Limits", limits_text(m)),
        ("Holds", holds_text(m)),
    ];
    if let Some(reason) = &m.stopped {
        lines.push(("Stopped by", format!("{reason:?}")));
    }
    lines.extend([
        ("Power", power_text(m)),
        ("Sleep", sleep_text(m).to_owned()),
        ("Settings", settings_text(m)),
        ("Errors", errors_text(m)),
    ]);
    for (name, value) in lines {
        let _ = write!(out, "\n{name}: {value}");
    }
    out
}

fn on(b: bool) -> &'static str {
    if b { "on" } else { "off" }
}

/// The items joined by `; `, or `none`.
fn list(items: &[String]) -> String {
    if items.is_empty() {
        "none".to_owned()
    } else {
        items.join("; ")
    }
}

fn helper_text(m: &Model) -> String {
    match (m.verdict, m.helper_holds) {
        (None, _) => "not asked yet".to_owned(),
        (Some(v), Some(n)) => format!("{v:?}, {n} holds"),
        (Some(v), None) => format!("{v:?}"),
    }
}

fn session_text(m: &Model, now: Now) -> String {
    match m.session {
        None => "off".to_owned(),
        Some(s) => match s.deadline {
            Some(d) => format!("on until {}", clock_time(m, d.wall, now)),
            None => format!("on since {}", clock_time(m, s.started_wall, now)),
        },
    }
}

fn options_text(m: &Model) -> String {
    let o = m.config.options;
    format!(
        "Lid-Closed Mode {}, App Watcher {}, Keep Screen On {}, Keep Screen Unlocked {}, \
         Only When Plugged In {}, Keep Disks Spinning {}",
        on(o.lid_closed),
        on(m.config.watch.enabled),
        on(o.screen_on),
        on(o.screen_unlocked),
        on(o.plugged_in_only),
        on(o.disks),
    )
}

fn limits_text(m: &Model) -> String {
    let limits = m.config.lid_closed;
    let floor = match limits.battery_floor {
        Floor::Off => "off".to_owned(),
        Floor::Percent(p) => format!("{p}%"),
    };
    format!(
        "battery floor {floor}, Sleep When Hot {}, Auto-Resume {}",
        on(limits.sleep_when_hot),
        on(limits.resume),
    )
}

fn holds_text(m: &Model) -> String {
    list(
        &m.holds
            .iter()
            .map(|(k, h)| {
                let name = match k {
                    HoldKey::Session => "your session".to_owned(),
                    HoldKey::Program(p) => p.to_string(),
                };
                let state = match h.state {
                    HoldState::Paused(l) => format!("paused ({l:?})"),
                    s => format!("{s:?}").to_lowercase(),
                };
                format!("{name} {state}")
            })
            .collect::<Vec<_>>(),
    )
}

fn power_text(m: &Model) -> String {
    let s = m.sys;
    let power = match (s.on_ac, s.battery) {
        (true, Some(p)) => format!("on power, battery {p}%"),
        (true, None) => "on power".to_owned(),
        (false, Some(p)) => format!("on battery, {p}%"),
        (false, None) => "on battery".to_owned(),
    };
    let heat = s
        .thermal
        .map_or_else(|| "unknown".to_owned(), |t| format!("{t:?}").to_lowercase());
    let lid = match (s.lid_closed, s.clamshell_causes_sleep) {
        (false, _) => "open",
        (true, true) => "closed",
        (true, false) => "closed, with a display",
    };
    format!("{power}, heat {heat}, lid {lid}")
}

fn sleep_text(m: &Model) -> &'static str {
    match (m.sys.sleep_disabled, m.sys.owned) {
        (false, _) => "allowed",
        (true, true) => "turned off by the helper",
        (true, false) => "turned off outside caffeinate2",
    }
}

fn settings_text(m: &Model) -> String {
    let state = if m.writes_blocked {
        "does not parse; writes blocked"
    } else if m.config_problem.is_some() {
        "has warnings"
    } else {
        "ok"
    };
    format!("{} ({state})", m.settings_path.display())
}

fn errors_text(m: &Model) -> String {
    list(
        &m.errors
            .iter()
            .map(|e| format!("{:?}: {}", e.kind, e.detail))
            .collect::<Vec<_>>(),
    )
}
