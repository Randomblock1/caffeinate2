//! Shared fixtures for the reducer tests and the view snapshots, and the renderer that prints a
//! `View` as a text mockup: `(H)` headers, `[x]` checkboxes, `»` subtitles, `▸` submenus.

use std::fmt::Write as _;
use std::path::PathBuf;
use std::time::Duration;

use libcaff::Kind;

use super::*;
use caffeinate2_core::attribution::{AppBundle, Attribution, ProgramKey, Via};

mod props;
mod reducer;
mod view;

/// 2026-11-22 20:05 UTC, which is 14:05 at −06:00 (`BASE_OFFSET`).
pub(super) const BASE: u64 = 1_795_377_900;
pub(super) const BASE_OFFSET: i32 = -6 * 3600;

/// The fixture zone: `BASE_OFFSET` all year.
pub(super) fn zone() -> jiff::tz::TimeZone {
    jiff::tz::TimeZone::fixed(jiff::tz::Offset::from_seconds(BASE_OFFSET).expect("offset"))
}

pub(super) fn secs(s: u64) -> Duration {
    Duration::from_secs(s)
}

/// `s` seconds after `BASE` on all three clocks (no sleep yet).
pub(super) fn t(s: u64) -> Now {
    Now {
        awake: secs(s),
        cont: secs(s),
        wall: Timestamp(secs(BASE + s)),
    }
}

/// The local wall-clock instant `h:mm` on the fixture day, as Unix seconds.
pub(super) fn local(h: u64, m: u64) -> i64 {
    let midnight = BASE - (14 * 3600 + 5 * 60);
    i64::try_from(midnight + h * 3600 + m * 60).unwrap()
}

pub(super) fn cfg(text: &str) -> Result<ConfigRead, Syntax> {
    settings::parse(text)
}

/// A started model with this settings text (empty: no file) and helper verdict.
pub(super) fn started(text: &str, verdict: Option<Verdict>) -> Model {
    let mut m = Model::default();
    update(
        &mut m,
        Event::Started {
            config: cfg(text),
            login_item: false,
            show_login_item: true,
            sys: System::default(),
            settings_path: PathBuf::from(
                "/Users/u/Library/Application Support/caffeinate2/config.toml",
            ),
            zone: zone(),
            clock12: false,
        },
        t(0),
    );
    if let Some(v) = verdict {
        update(&mut m, Event::HelperProbed(v), t(0));
    }
    m
}

pub(super) fn cmd_key(name: &str) -> ProgramKey {
    ProgramKey::cmd(name)
}

pub(super) fn prog(name: &str) -> HoldKey {
    HoldKey::Program(cmd_key(name))
}

/// An attributed holder: `cmd:<name>`, or an app when `bundle_id` is given.
pub(super) fn holder(name: &str, bundle_id: Option<&str>, pid: i32) -> Attribution {
    let (key, app) = match bundle_id {
        Some(id) => (
            ProgramKey::app(id),
            Some(AppBundle::new(
                format!("/Applications/{name}.app"),
                name,
                Some(id.to_owned()),
            )),
        ),
        None => (ProgramKey::cmd(name), None),
    };
    Attribution {
        subject: pid,
        key,
        name: name.to_owned(),
        app,
        path: None,
        via: Via::Itself,
        system: false,
    }
}

pub(super) fn polled(m: &Model, holders: Vec<(Attribution, Kind)>) -> Event {
    Event::Polled {
        sys: m.sys,
        holders: Some(holders),
    }
}

pub(super) fn active(key: HoldKey) -> Event {
    Event::Hold(key, HoldUpdate::Event(HoldEvent::Active))
}

pub(super) fn has(fx: &[Effect], pred: impl Fn(&Effect) -> bool) -> bool {
    fx.iter().any(pred)
}

pub(super) fn opens(fx: &[Effect]) -> Vec<HoldKey> {
    fx.iter()
        .filter_map(|e| match e {
            Effect::HoldOpen { key, .. } => Some(key.clone()),
            _ => None,
        })
        .collect()
}

/// The keys of `HoldChange` effects, in order.
pub(super) fn changes(fx: &[Effect]) -> Vec<HoldKey> {
    fx.iter()
        .filter_map(|e| match e {
            Effect::HoldChange { key, .. } => Some(key.clone()),
            _ => None,
        })
        .collect()
}

pub(super) fn closes(fx: &[Effect]) -> Vec<HoldKey> {
    fx.iter()
        .filter_map(|e| match e {
            Effect::HoldClose { key } => Some(key.clone()),
            _ => None,
        })
        .collect()
}

/// Answers the effects as a healthy shell would (local assertions held, holds active, saves
/// written), until nothing new is asked for.
pub(super) fn settle(m: &mut Model, mut fx: Vec<Effect>, now: Now) {
    for _ in 0..8 {
        let mut next = Vec::new();
        for e in fx {
            let answer = match e {
                Effect::SetLocal { want, .. } => Event::LocalDone(Ok(want)),
                Effect::HoldOpen { key, .. } => active(key),
                Effect::SaveConfig(_) => Event::SaveDone(Ok(())),
                _ => continue,
            };
            next.extend(update(m, answer, now));
        }
        if next.is_empty() {
            return;
        }
        fx = next;
    }
}

pub(super) fn run(m: &mut Model, e: Event, now: Now) {
    let fx = update(m, e, now);
    settle(m, fx, now);
}

/// The view as a text mockup, with the submenus of the rows in `expand` drawn below their row.
pub(super) fn render(v: &View, expand: &[&str]) -> String {
    let image = match (v.icon.awake, v.icon.session) {
        (true, false) => "cup-filled",
        (false, false) => "cup-outline",
        (true, true) => "cup-filled-bar",
        (false, true) => "cup-outline-bar",
    };
    let badge = match v.icon.badge {
        None => "",
        Some(Badge::Attention) => " + amber dot",
        Some(Badge::Alert) => " + red dot",
    };
    let mut out = format!(
        "icon: {image}{badge}\ntitle: {:?}\ntooltip: {}\n\n",
        v.title, v.tooltip
    );
    render_items(&v.menu, "", expand, &mut out);
    out
}

fn render_items(items: &[Item], indent: &str, expand: &[&str], out: &mut String) {
    for item in items {
        match item {
            Item::Header(t) => {
                let _ = writeln!(out, "{indent}(H) {t}");
            }
            Item::Separator => {
                let _ = writeln!(out, "{indent}───");
            }
            Item::Row {
                id,
                title,
                subtitle,
                image,
                state,
                enabled,
                key_equiv,
                submenu,
                ..
            } => {
                let check = match state {
                    Check::None => "",
                    Check::Off => "[ ] ",
                    Check::On => "[x] ",
                };
                let image = match image {
                    None => "",
                    Some(Image::Warning) => "⚠ ",
                    Some(Image::App(_) | Image::AppId(_)) => "{icon} ",
                };
                let mut line = format!("{check}{image}{title}");
                if !enabled {
                    line.push_str("  (disabled)");
                }
                let pad = |line: &mut String, col: usize| {
                    let len = line.chars().count();
                    line.push_str(&" ".repeat(col.saturating_sub(len).max(1)));
                };
                if submenu.is_some() {
                    pad(&mut line, 46);
                    line.push('▸');
                } else if let Some(KeyEquiv(c)) = key_equiv {
                    pad(&mut line, 45);
                    line.push('⌘');
                    line.push(c.to_ascii_uppercase());
                }
                let _ = writeln!(out, "{indent}{line}");
                if let Some(sub) = subtitle {
                    let lead = if *state == Check::None {
                        "  "
                    } else {
                        "      "
                    };
                    let _ = writeln!(out, "{indent}{lead}» {sub}");
                }
                if let Some(items) = submenu
                    && expand.contains(&id.0.as_str())
                {
                    render_items(items, &format!("{indent}    │ "), expand, out);
                }
            }
        }
    }
}

/// The row with this id, searching submenus.
pub(super) fn find<'v>(items: &'v [Item], id: &str) -> Option<&'v Item> {
    items.iter().find_map(|item| match item {
        Item::Row { id: rid, .. } if rid.0 == id => Some(item),
        Item::Row {
            submenu: Some(sub), ..
        } => find(sub, id),
        _ => None,
    })
}

pub(super) fn subtitle_of(v: &View, id: &str) -> Option<String> {
    match find(&v.menu, id) {
        Some(Item::Row { subtitle, .. }) => subtitle.clone(),
        _ => None,
    }
}

pub(super) fn header_of(v: &View) -> &str {
    match v.menu.first() {
        Some(Item::Header(h)) => h,
        _ => panic!("the menu starts with the status header"),
    }
}

/// Titles of the ⚠ rows, in order.
pub(super) fn warnings(v: &View) -> Vec<String> {
    v.menu
        .iter()
        .filter_map(|i| match i {
            Item::Row {
                title,
                image: Some(Image::Warning),
                ..
            } => Some(title.clone()),
            _ => None,
        })
        .collect()
}
