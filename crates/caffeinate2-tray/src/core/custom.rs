//! The Custom… popover's pure parse, preview line and command, over `duration`'s one `WHEN`
//! grammar. The popover gives the zone a clock time resolves in.

use jiff::tz::TimeZone;

use super::strings::{self as s, fill};
use super::{Cmd, Timestamp, view};
use caffeinate2_core::duration::{self, Clock, WhenError};
use caffeinate2_core::settings::Floor;

/// What the popover asks for: a time for your session (Custom… under Keep Awake For), or a
/// battery floor (Custom… under Lid-Closed Safety).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ask {
    Time,
    Floor,
}

/// The popover's label, also what VoiceOver reads for the field.
#[must_use]
pub fn ask_label(ask: Ask) -> &'static str {
    match ask {
        Ask::Time => s::CUSTOM_LABEL,
        Ask::Floor => s::FLOOR_LABEL,
    }
}

/// The battery floor field: a whole percent from 1 to 100, with or without `%`.
#[must_use]
pub fn parse_floor(text: &str) -> Option<u8> {
    let text = text.trim();
    let digits = text.strip_suffix('%').unwrap_or(text).trim_end();
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse::<u8>().ok().filter(|p| (1..=100).contains(p))
}

/// The floor popover's preview line and command for `text`.
#[must_use]
pub fn floor_preview(text: &str) -> (Preview, Option<Cmd>) {
    match parse_floor(text) {
        Some(p) => (
            Preview {
                text: fill(s::FLOOR_PREVIEW, &[("percent", &p.to_string())]),
                error: false,
            },
            Some(Cmd::SetBatteryFloor(Floor::Percent(p))),
        ),
        None => (
            Preview {
                text: s::FLOOR_TRY.to_owned(),
                error: true,
            },
            None,
        ),
    }
}

/// What the field holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CustomParse {
    /// The `part *( sep part )` form, within the bounds: whole seconds.
    Duration(u64),
    /// A clock time: `until 17:30`, `until 5pm`, or the time alone.
    Clock(Clock),
    /// A bare integer: caff reads it as seconds, a menu reader would expect minutes.
    NeedsUnit,
    /// A duration in the grammar that cannot be used: too short, too long, or a unit given twice.
    Unusable(WhenError),
    Invalid,
}

impl CustomParse {
    /// The instant the session would end, from `now` (Unix seconds).
    #[must_use]
    pub fn target(self, now: i64, zone: &TimeZone) -> Option<i64> {
        match self {
            CustomParse::Duration(secs) => {
                Some(now.saturating_add(i64::try_from(secs).unwrap_or(i64::MAX)))
            }
            CustomParse::Clock(c) => {
                let now = jiff::Timestamp::from_second(now).ok()?;
                Some(duration::resolve(c, now, zone)?.timestamp().as_second())
            }
            CustomParse::NeedsUnit | CustomParse::Unusable(_) | CustomParse::Invalid => None,
        }
    }
}

/// Parses the field, case-insensitively, ignoring surrounding white space.
#[must_use]
pub fn parse_custom(text: &str) -> CustomParse {
    let text = text.trim();
    if let Some(clock) = duration::parse_time(text) {
        return CustomParse::Clock(clock);
    }
    if !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()) {
        return CustomParse::NeedsUnit;
    }
    match duration::parse_parts(text) {
        Some(Ok(secs)) => CustomParse::Duration(secs),
        Some(Err(e)) => CustomParse::Unusable(e),
        None => CustomParse::Invalid,
    }
}

/// The live preview line; `error` lines use the system red text colour.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Preview {
    pub text: String,
    pub error: bool,
}

/// The preview for `parsed`, whose [`CustomParse::target`] is `target`, shown in `zone` next to
/// `now` (Unix seconds), so a time in a DST gap shows where it lands and one past midnight says
/// tomorrow; on the 12-hour clock with `clock12`, whose examples the error line gives too.
#[must_use]
pub fn custom_preview(
    parsed: CustomParse,
    target: Option<i64>,
    now: i64,
    zone: &TimeZone,
    clock12: bool,
) -> Preview {
    let error = |text: &str| Preview {
        text: text.to_owned(),
        error: true,
    };
    match (parsed, target) {
        (CustomParse::NeedsUnit, _) => error(s::PREVIEW_ADD_UNIT),
        (CustomParse::Unusable(WhenError::TooShort), _) => error(s::PREVIEW_TOO_SHORT),
        (CustomParse::Unusable(WhenError::TooLong), _) => error(s::PREVIEW_TOO_LONG),
        (CustomParse::Unusable(WhenError::Repeated(unit)), _) => {
            error(&fill(s::PREVIEW_REPEATED, &[("unit", unit.name())]))
        }
        (CustomParse::Duration(_) | CustomParse::Clock(_), Some(t)) => {
            let at = Timestamp::from_unix_secs;
            let time = view::local_time(at(t), at(now), zone, clock12);
            Preview {
                text: fill(s::PREVIEW_UNTIL, &[("time", &time)]),
                error: false,
            }
        }
        _ if clock12 => error(s::PREVIEW_TRY_12),
        _ => error(s::PREVIEW_TRY),
    }
}

/// The floor field's placeholder.
#[must_use]
pub fn floor_placeholder() -> &'static str {
    s::FLOOR_PLACEHOLDER
}

/// The floor popover's button.
#[must_use]
pub fn floor_button() -> &'static str {
    s::FLOOR_SET
}

/// The field's placeholder: examples on the clock the locale shows.
#[must_use]
pub fn custom_placeholder(clock12: bool) -> &'static str {
    if clock12 {
        s::CUSTOM_PLACEHOLDER_12
    } else {
        s::CUSTOM_PLACEHOLDER
    }
}

/// The popover's button: Start, or Change while your session runs.
#[must_use]
pub fn custom_button(session_on: bool) -> &'static str {
    if session_on {
        s::CUSTOM_CHANGE
    } else {
        s::CUSTOM_START
    }
}

/// What Return and the button send: `CustomEntered` for a duration (the reducer keeps it in `recent`), else
/// `StartUntil` or `ChangeUntil` with the resolved `target`. `None` when the field is not valid.
#[must_use]
pub fn custom_command(
    parsed: CustomParse,
    text: &str,
    target: Option<i64>,
    session_on: bool,
) -> Option<Cmd> {
    match parsed {
        CustomParse::Duration(_) => Some(Cmd::CustomEntered(text.trim().to_owned())),
        CustomParse::Clock(_) => {
            let t = Timestamp::from_unix_secs(target?);
            Some(if session_on {
                Cmd::ChangeUntil(t)
            } else {
                Cmd::StartUntil(t)
            })
        }
        CustomParse::NeedsUnit | CustomParse::Unusable(_) | CustomParse::Invalid => None,
    }
}
