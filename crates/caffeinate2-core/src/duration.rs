//! `caffeinate2_core::duration`: the one `WHEN` grammar of `caff` and the tray's Custom… field,
//! and the local-time arithmetic around it, through `jiff` in the system zone.
//!
//! `WHEN` is a duration (`90`, `45s`, `90m`, `1h30m`, `1h 30m`, `2 hours`, `1w`, `1 hour and 30
//! minutes`), or a clock time (`until 17:30`, `until 5pm`, `until 5:30pm`, or the time alone:
//! `17:30`, `5:30pm`). Surrounding white space is ignored and letters may be any case.
//!
//! Matching is two-stage. Text that does not match the grammar is `None` (for caff: no `WHEN`
//! there, or "is not a duration"). Text that matches but repeats a unit, rounds to under 1 s or is
//! over 365 days is `Some(Err(_))`: it still counts as a `WHEN` for the greedy rule, so `caff 0
//! make` says the duration must be at least 1 second, not that there is no command named `0`.
//!
//! A clock time resolves to the next such local time after now ([`resolve`]), in a
//! [`TimeZone`], so a daylight-saving change is honoured: a time in a spring-forward gap moves
//! forward by the gap, and of a time that happens twice the next one is taken. [`local_time`]
//! writes an instant back as the menu shows it, `17:30` or `17:30 tomorrow`.

use std::ffi::OsStr;
use std::fmt;

use jiff::civil::Date;
use jiff::tz::{AmbiguousOffset, TimeZone};
use jiff::{Timestamp, ZonedDateTime};

const MINUTE: u64 = 60;
const HOUR: u64 = 60 * MINUTE;
const DAY: u64 = 24 * HOUR;
const WEEK: u64 = 7 * DAY;

/// The longest duration, in seconds: 365 days.
pub const MAX_SECS: u64 = 365 * DAY;

/// The most tokens one `WHEN` run may span (the greedy operand rule).
pub const MAX_RUN: usize = 8;

/// A parsed `WHEN`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum When {
    /// A length in whole seconds, 1 to [`MAX_SECS`].
    Duration(u64),
    /// A clock time, still to be resolved with [`resolve`].
    Deadline(Clock),
}

/// A 24-hour wall-clock time, `hour` 0-23 and `minute` 0-59.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Clock {
    pub hour: u8,
    pub minute: u8,
}

/// A duration that matches the grammar but cannot be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WhenError {
    /// A unit given twice (`1h 1h`): which one was meant is unclear.
    Repeated(Unit),
    /// Rounds to 0 s ("the duration must be at least 1 second").
    TooShort,
    /// Over 365 days ("the duration is too long").
    TooLong,
}

/// A duration unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unit {
    Second,
    Minute,
    Hour,
    Day,
    Week,
}

impl Unit {
    const ALL: [Unit; 5] = [
        Unit::Second,
        Unit::Minute,
        Unit::Hour,
        Unit::Day,
        Unit::Week,
    ];

    /// The unit in words, for messages.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Unit::Second => "seconds",
            Unit::Minute => "minutes",
            Unit::Hour => "hours",
            Unit::Day => "days",
            Unit::Week => "weeks",
        }
    }

    const fn secs(self) -> u64 {
        match self {
            Unit::Second => 1,
            Unit::Minute => MINUTE,
            Unit::Hour => HOUR,
            Unit::Day => DAY,
            Unit::Week => WEEK,
        }
    }

    fn of(word: &[u8]) -> Option<Unit> {
        Some(match word {
            b"s" | b"sec" | b"secs" | b"second" | b"seconds" => Unit::Second,
            b"m" | b"min" | b"mins" | b"minute" | b"minutes" => Unit::Minute,
            b"h" | b"hr" | b"hrs" | b"hour" | b"hours" => Unit::Hour,
            b"d" | b"day" | b"days" => Unit::Day,
            b"w" | b"wk" | b"wks" | b"week" | b"weeks" => Unit::Week,
            _ => return None,
        })
    }
}

/// The canonical form: largest units first, zeros omitted (`45s`, `10m`, `1h30m`, `9d4h`; weeks
/// are written as days), and `until 17:30` with a two-digit hour.
impl fmt::Display for When {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            When::Duration(0) => f.write_str("0s"),
            When::Duration(secs) => {
                let parts = [
                    (secs / DAY, 'd'),
                    (secs % DAY / HOUR, 'h'),
                    (secs % HOUR / MINUTE, 'm'),
                    (secs % MINUTE, 's'),
                ];
                for (n, unit) in parts {
                    if n != 0 {
                        write!(f, "{n}{unit}")?;
                    }
                }
                Ok(())
            }
            When::Deadline(clock) => write!(f, "until {clock}"),
        }
    }
}

/// `HH:MM`, two digits each.
impl fmt::Display for Clock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:02}:{:02}", self.hour, self.minute)
    }
}

/// Parses one `WHEN`: a clock time, a bare integer (seconds), or the `part *( sep part )`
/// duration form.
#[must_use]
pub fn parse_when(text: &str) -> Option<Result<When, WhenError>> {
    let text = text.trim();
    if let Some(clock) = parse_time(text) {
        return Some(Ok(When::Deadline(clock)));
    }
    if !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()) {
        return Some(bounded(decimal(text.as_bytes())).map(When::Duration));
    }
    Some(parse_parts(text)?.map(When::Duration))
}

/// The duration form alone, without the bare integer: what the tray's Custom… accepts as a
/// duration (a bare number there could mean minutes). Returns whole seconds, rounded half up.
#[must_use]
pub fn parse_parts(text: &str) -> Option<Result<u64, WhenError>> {
    let lower = text.trim().to_ascii_lowercase();
    let mut s = Scanner {
        bytes: lower.as_bytes(),
        at: 0,
    };
    let mut seen = [false; Unit::ALL.len()];
    let mut repeated = None;
    let mut whole: u64 = 0;
    let mut fractions: Vec<(&[u8], u64)> = Vec::with_capacity(4);
    loop {
        let integer = s.digits();
        if integer.is_empty() {
            return None;
        }
        let fraction = if s.eat(b'.') {
            let digits = s.digits();
            if digits.is_empty() {
                return None;
            }
            digits
        } else {
            &[]
        };
        s.spaces();
        let unit = Unit::of(s.letters())?;
        let index = Unit::ALL.iter().position(|u| *u == unit).unwrap_or(0);
        if std::mem::replace(&mut seen[index], true) {
            repeated.get_or_insert(unit);
        }
        whole = whole.saturating_add(decimal(integer).saturating_mul(unit.secs()));
        fractions.push((fraction, unit.secs()));

        if s.at_end() {
            break;
        }
        // sep = [ws] | [ws] "," [ws] | ws "and" ws | [ws] "," ws "and" ws
        let mut spaces_before = s.spaces();
        if s.eat(b',') {
            spaces_before = s.spaces();
        }
        let word = s.letters();
        if !word.is_empty() && (spaces_before == 0 || word != b"and" || s.spaces() == 0) {
            return None;
        }
    }
    if let Some(unit) = repeated {
        return Some(Err(WhenError::Repeated(unit)));
    }
    Some(bounded(whole.saturating_add(fraction_seconds(&fractions))))
}

/// A clock time: `until` and a time, or the time alone. A time is `H:MM` or `HH:MM` on the
/// 24-hour clock, or `H`, `H:MM` with `am` or `pm` (1 to 12, a space before it allowed).
#[must_use]
pub fn parse_time(text: &str) -> Option<Clock> {
    let lower = text.trim().to_ascii_lowercase();
    let time = match lower.strip_prefix("until") {
        Some(rest) => {
            let time = rest.trim_start_matches(' ');
            if time.len() == rest.len() {
                return None;
            }
            time
        }
        None => &lower,
    };
    clock(time)
}

fn clock(text: &str) -> Option<Clock> {
    let (body, pm) = match (text.strip_suffix("am"), text.strip_suffix("pm")) {
        (Some(body), _) => (body.trim_end_matches(' '), Some(false)),
        (_, Some(body)) => (body.trim_end_matches(' '), Some(true)),
        _ => (text, None),
    };
    let digits = |s: &str, lengths: std::ops::RangeInclusive<usize>| {
        (lengths.contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit()))
            .then(|| s.parse::<u8>().ok())
            .flatten()
    };
    let (hour, minute) = match body.split_once(':') {
        Some((h, m)) => (digits(h, 1..=2)?, digits(m, 2..=2).filter(|m| *m <= 59)?),
        // A bare hour only with am or pm: `until 5` could be either.
        None if pm.is_some() => (digits(body, 1..=2)?, 0),
        None => return None,
    };
    let hour = match pm {
        None => hour,
        Some(_) if !(1..=12).contains(&hour) => return None,
        Some(pm) => hour % 12 + if pm { 12 } else { 0 },
    };
    (hour <= 23).then_some(Clock { hour, minute })
}

/// The greedy operand rule's run: the longest run of 1 to [`MAX_RUN`] tokens from
/// the start of `tokens` whose space-joined text is a `WHEN`, as `(token count, value)`. A token
/// equal to `--` or starting with `-`, and any token that is not UTF-8, ends the candidates.
/// `None` when no run matches the grammar; the caller decides between "no `WHEN`", "is not a
/// duration" and "is not a time" (a run starting at `until`).
#[must_use]
pub fn longest_run<S: AsRef<OsStr>>(tokens: &[S]) -> Option<(usize, Result<When, WhenError>)> {
    let words: Vec<&str> = tokens
        .iter()
        .take(MAX_RUN)
        .map_while(|t| t.as_ref().to_str().filter(|w| !w.starts_with('-')))
        .collect();
    (1..=words.len())
        .rev()
        .find_map(|n| parse_when(&words[..n].join(" ")).map(|when| (n, when)))
}

/// The next local wall-clock `clock` strictly after `now` in `tz`: today's if it is still ahead,
/// else tomorrow's. A time in a gap moves forward by the gap; of a time that happens twice today,
/// the first one still ahead. `None` only near the ends of `jiff`'s range.
#[must_use]
pub fn resolve(clock: Clock, now: Timestamp, tz: &TimeZone) -> Option<ZonedDateTime> {
    let date = now.to_zoned_datetime(tz.clone()).date();
    let tomorrow = date.tomorrow().ok()?;
    let at = |date: Date| {
        let dt = date.at(
            i8::try_from(clock.hour).ok()?,
            i8::try_from(clock.minute).ok()?,
            0,
            0,
        );
        Some(tz.to_ambiguous_zoned_datetime(dt))
    };
    let today = at(date)?;
    let candidates = if matches!(today.offset(), AmbiguousOffset::Fold { .. }) {
        [today.clone().earlier().ok(), today.later().ok()]
    } else {
        [today.compatible().ok(), None]
    };
    if let Some(z) = candidates
        .into_iter()
        .flatten()
        .find(|z| z.timestamp() > now)
    {
        return Some(z);
    }
    at(tomorrow)?.compatible().ok()
}

/// How long until `clock`, from `now`, in whole seconds, at least 1.
#[must_use]
pub fn until_secs(clock: Clock, now: Timestamp, tz: &TimeZone) -> u64 {
    resolve(clock, now, tz)
        .map(|z| z.timestamp().as_second().saturating_sub(now.as_second()))
        .and_then(|s| u64::try_from(s).ok())
        .unwrap_or(0)
        .max(1)
}

/// [`until_secs`] from now in the system zone: what `caff until 17:30` holds for.
#[must_use]
pub fn secs_until_local(clock: Clock) -> u64 {
    until_secs(clock, Timestamp::now(), &TimeZone::system())
}

/// `at` as local time in `tz`, the way the menu shows it next to `now`: `17:30`, then `17:30
/// tomorrow` or `23:10 yesterday` across one midnight, and `Dec 9 17:30` further away. The offset
/// is the one at `at`, so a time across a daylight-saving change reads as the clock will show it.
#[must_use]
pub fn local_time(at: Timestamp, now: Timestamp, tz: &TimeZone) -> String {
    local_time_in(at, now, tz, false)
}

/// [`local_time`] on the 24-hour clock (`17:30`) or, with `hour12`, the 12-hour one (`5:30 PM`),
/// as the user's locale shows times.
#[must_use]
pub fn local_time_in(at: Timestamp, now: Timestamp, tz: &TimeZone, hour12: bool) -> String {
    let at = at.to_zoned_datetime(tz.clone());
    let today = now.to_zoned_datetime(tz.clone()).date();
    let time = at
        .strftime(if hour12 { "%-I:%M %p" } else { "%H:%M" })
        .to_string();
    let date = at.date();
    if date == today {
        time
    } else if today.tomorrow().ok() == Some(date) {
        format!("{time} tomorrow")
    } else if today.yesterday().ok() == Some(date) {
        format!("{time} yesterday")
    } else {
        format!("{} {time}", at.strftime("%b %-d"))
    }
}

fn bounded(secs: u64) -> Result<u64, WhenError> {
    match secs {
        0 => Err(WhenError::TooShort),
        s if s > MAX_SECS => Err(WhenError::TooLong),
        s => Ok(s),
    }
}

/// The value of ASCII digits, saturating: anything that large is over the bound anyway.
fn decimal(digits: &[u8]) -> u64 {
    digits.iter().fold(0u64, |n, d| {
        n.saturating_mul(10).saturating_add(u64::from(d - b'0'))
    })
}

/// The whole seconds in the sum of every part's fractional digits times its unit, rounded half
/// up. Exact for any number of digits: a column-wise decimal sum from the last digit, where only
/// the carry out of the first fractional column (whole seconds) and that column's digit (the
/// rounding digit) are kept.
fn fraction_seconds(fractions: &[(&[u8], u64)]) -> u64 {
    let width = fractions.iter().map(|(d, _)| d.len()).max().unwrap_or(0);
    let mut carry: u64 = 0;
    let mut first_digit: u64 = 0;
    for column in (0..width).rev() {
        // At most 9 * (1 + 60 + 3600 + 86400 + 604800) plus a carry below a tenth of the
        // previous sum: no overflow.
        let mut sum = carry;
        for (digits, unit) in fractions {
            if let Some(d) = digits.get(column) {
                sum += u64::from(d - b'0') * unit;
            }
        }
        first_digit = sum % 10;
        carry = sum / 10;
    }
    carry + u64::from(first_digit >= 5)
}

struct Scanner<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Scanner<'a> {
    fn at_end(&self) -> bool {
        self.at == self.bytes.len()
    }

    fn take_while(&mut self, keep: impl Fn(u8) -> bool) -> &'a [u8] {
        let start = self.at;
        while self.bytes.get(self.at).is_some_and(|b| keep(*b)) {
            self.at += 1;
        }
        &self.bytes[start..self.at]
    }

    fn digits(&mut self) -> &'a [u8] {
        self.take_while(|b| b.is_ascii_digit())
    }

    fn letters(&mut self) -> &'a [u8] {
        self.take_while(|b| b.is_ascii_alphabetic())
    }

    fn spaces(&mut self) -> usize {
        self.take_while(|b| b == b' ').len()
    }

    fn eat(&mut self, byte: u8) -> bool {
        let hit = self.bytes.get(self.at) == Some(&byte);
        if hit {
            self.at += 1;
        }
        hit
    }
}

#[cfg(test)]
mod tests {
    use jiff::tz::Offset;
    use proptest::prelude::*;

    use super::*;

    fn secs(text: &str) -> Option<Result<u64, WhenError>> {
        parse_when(text).map(|r| {
            r.map(|w| match w {
                When::Duration(s) => s,
                When::Deadline(c) => panic!("{text:?} parsed as deadline {c}"),
            })
        })
    }

    fn clock(hour: u8, minute: u8) -> Clock {
        Clock { hour, minute }
    }

    fn fixed(seconds: i32) -> TimeZone {
        TimeZone::fixed(Offset::from_seconds(seconds).expect("offset"))
    }

    /// The zone the daylight-saving cases use; the system's tzdb (`/usr/share/zoneinfo`) has it.
    fn new_york() -> TimeZone {
        TimeZone::get("America/New_York").expect("America/New_York in the system tzdb")
    }

    fn ts(secs: i64) -> Timestamp {
        Timestamp::from_second(secs).expect("in range")
    }

    // ---- DU-01-DU-07: durations ----

    #[test]
    fn du_01_bare_integer_is_seconds() {
        assert_eq!(secs("90"), Some(Ok(90)));
    }

    #[test]
    fn du_02_ten_minutes() {
        for text in ["10m", "10 m", "10 min", "10 minutes"] {
            assert_eq!(secs(text), Some(Ok(600)), "{text:?}");
        }
        assert_eq!(
            longest_run(&["10", "m"]),
            Some((2, Ok(When::Duration(600))))
        );
        assert_eq!(
            longest_run(&["10", "minutes"]),
            Some((2, Ok(When::Duration(600))))
        );
    }

    #[test]
    fn du_03_an_hour_and_a_half() {
        for text in [
            "90m",
            "1h30m",
            "1h 30m",
            "1 hour 30 minutes",
            "1 hour and 30 minutes",
            "1h, 30m",
            "1.5 hours",
        ] {
            assert_eq!(secs(text), Some(Ok(5400)), "{text:?}");
        }
        let as_argv: [&[&str]; 5] = [
            &["1h30m"],
            &["1h", "30m"],
            &["1", "hour", "30", "minutes"],
            &["1 hour and 30 minutes"],
            &["1h,", "30m"],
        ];
        for tokens in as_argv {
            assert_eq!(
                longest_run(tokens),
                Some((tokens.len(), Ok(When::Duration(5400)))),
                "{tokens:?}"
            );
        }
    }

    #[test]
    fn du_04_fractions_of_large_units() {
        assert_eq!(secs("1.5h"), Some(Ok(5400)));
        assert_eq!(secs("0.5d"), Some(Ok(43_200)));
        assert_eq!(secs("0.5w"), Some(Ok(302_400)));
    }

    #[test]
    fn du_05_rounding_half_up() {
        assert_eq!(secs("1.5s"), Some(Ok(2)));
        assert_eq!(secs("0.4s"), Some(Err(WhenError::TooShort)));
        assert_eq!(secs("0.5s"), Some(Ok(1)));
    }

    #[test]
    fn du_06_zero_is_too_short() {
        assert_eq!(secs("0"), Some(Err(WhenError::TooShort)));
        assert_eq!(secs("0s"), Some(Err(WhenError::TooShort)));
    }

    #[test]
    fn du_07_over_a_year_is_too_long() {
        assert_eq!(secs("366d"), Some(Err(WhenError::TooLong)));
        assert_eq!(secs("53w"), Some(Err(WhenError::TooLong)));
    }

    #[test]
    fn weeks() {
        for text in ["1w", "1 week", "1 WEEK", "1wk", "7d"] {
            assert_eq!(secs(text), Some(Ok(7 * 86_400)), "{text:?}");
        }
        assert_eq!(secs("2 weeks 1 day"), Some(Ok(15 * 86_400)));
        assert_eq!(secs("52w"), Some(Ok(364 * 86_400)));
    }

    #[test]
    fn surrounding_white_space_is_ignored() {
        for text in [" 10m", "10m ", "\t10m\n", "  10 minutes  "] {
            assert_eq!(secs(text), Some(Ok(600)), "{text:?}");
        }
        assert_eq!(parse_parts(" 45m "), Some(Ok(2700)));
        assert_eq!(
            parse_when("  until 5pm "),
            Some(Ok(When::Deadline(clock(17, 0))))
        );
    }

    #[test]
    fn a_repeated_unit_is_its_own_error() {
        for (text, unit) in [
            ("1h1h", Unit::Hour),
            ("1h 2 hours", Unit::Hour),
            ("1s 1sec", Unit::Second),
            ("1h 30m 15m", Unit::Minute),
            ("1w 2 weeks", Unit::Week),
        ] {
            assert_eq!(secs(text), Some(Err(WhenError::Repeated(unit))), "{text:?}");
        }
        // The grammar is checked first: a repeat followed by garbage is no `WHEN` at all.
        assert_eq!(parse_when("1h 1h x"), None);
        // A repeat beats the bounds.
        assert_eq!(secs("0s 0s"), Some(Err(WhenError::Repeated(Unit::Second))));
        assert_eq!(Unit::Hour.name(), "hours");
    }

    // ---- DL-01-DL-06: deadlines; `now` is written as its UTC instant ----

    fn hold(hour: u8, minute: u8, now: i64, tz: &TimeZone) -> i64 {
        resolve(clock(hour, minute), ts(now), tz)
            .expect("representable")
            .timestamp()
            .as_second()
            - now
    }

    #[test]
    fn dl_01_later_today() {
        // 2026-11-21 12:00:00 +01:00
        assert_eq!(hold(17, 30, 1_795_258_800, &fixed(3600)), 19_800);
    }

    #[test]
    fn dl_02_earlier_means_tomorrow() {
        assert_eq!(hold(9, 0, 1_795_258_800, &fixed(3600)), 75_600);
    }

    #[test]
    fn dl_03_equal_to_now_means_tomorrow() {
        // 2026-11-21 17:30:00 +01:00
        assert_eq!(hold(17, 30, 1_795_278_600, &fixed(3600)), 86_400);
    }

    #[test]
    fn dl_04_midnight_thirty_seconds_away() {
        // 2026-11-21 23:59:30 +01:00
        assert_eq!(hold(0, 0, 1_795_301_970, &fixed(3600)), 30);
    }

    #[test]
    fn dl_05_time_in_the_spring_gap_moves_forward() {
        // 2026-03-08 01:00:00 EST; 02:30 does not exist, 03:30 EDT is 1 h 30 min away.
        assert_eq!(hold(2, 30, 1_772_949_600, &new_york()), 5400);
    }

    #[test]
    fn dl_06_fall_back_night() {
        // 2026-11-01 00:00:00 EDT: 01:30 happens twice, the first is EDT.
        let now = 1_793_505_600;
        assert_eq!(hold(1, 30, now, &new_york()), 5400);
        assert_eq!(hold(3, 0, now, &new_york()), 14_400);
        // 01:10 EST, the second pass: the second 01:30 is still ahead today.
        assert_eq!(hold(1, 30, 1_793_513_400, &new_york()), 1200);
    }

    #[test]
    fn local_date_ahead_of_or_behind_the_utc_date() {
        // 2026-11-22 04:00 UTC is 2026-11-21 20:00 at −08:00 and 2026-11-22 18:00 at +14:00.
        let now = 1_795_320_000;
        assert_eq!(hold(21, 0, now, &fixed(-8 * 3600)), 3600);
        assert_eq!(hold(19, 0, now, &fixed(-8 * 3600)), 23 * 3600);
        assert_eq!(hold(19, 0, now, &fixed(14 * 3600)), 3600);
        assert_eq!(hold(17, 0, now, &fixed(14 * 3600)), 23 * 3600);
    }

    #[test]
    fn fall_back_day_holds_up_to_twenty_five_hours() {
        // 2026-10-31 23:59 EDT; `until 23:58` is the next day, 25 h minus a minute later.
        let now = 1_793_505_540;
        assert_eq!(hold(23, 58, now, &new_york()), 25 * 3600 - 60);
    }

    #[test]
    fn extreme_now_does_not_panic() {
        for now in [Timestamp::MIN, ts(-1), ts(0), ts(1), Timestamp::MAX] {
            let _ = resolve(clock(12, 0), now, &new_york());
            assert!(until_secs(clock(12, 0), now, &fixed(0)) >= 1);
        }
        assert_eq!(hold(0, 0, 0, &fixed(0)), 86_400);
        assert_eq!(hold(0, 0, -1, &fixed(0)), 1);
    }

    // ---- local_time ----

    #[test]
    fn local_time_names_the_day_when_it_is_not_today() {
        let tz = fixed(3600);
        // 2026-11-21 12:00 +01:00
        let now = ts(1_795_258_800);
        let at = |secs: i64| local_time(ts(1_795_258_800 + secs), now, &tz);
        assert_eq!(at(5 * 3600 + 30 * 60), "17:30");
        assert_eq!(at(11 * 3600 + 59 * 60), "23:59");
        assert_eq!(at(12 * 3600), "00:00 tomorrow");
        assert_eq!(at(-13 * 3600), "23:00 yesterday");
        assert_eq!(at(2 * 86_400), "Nov 23 12:00");
    }

    #[test]
    fn local_time_on_the_12_hour_clock() {
        let tz = fixed(3600);
        let now = ts(1_795_258_800);
        let at = |secs: i64| local_time_in(ts(1_795_258_800 + secs), now, &tz, true);
        assert_eq!(at(5 * 3600 + 30 * 60), "5:30 PM");
        assert_eq!(at(-3 * 3600 - 55 * 60), "8:05 AM");
        assert_eq!(at(12 * 3600), "12:00 AM tomorrow");
    }

    // Bug 4.9: the offset is the one at the instant shown, not at now.
    #[test]
    fn local_time_uses_the_offset_at_the_instant() {
        // 2026-11-01 00:30 EDT; three hours later the clocks read 02:30 EST.
        let now = 1_793_507_400;
        assert_eq!(
            local_time(ts(now + 3 * 3600), ts(now), &new_york()),
            "02:30"
        );
        // 2026-03-08 01:30 EST; one hour later is 03:30 EDT.
        let now = 1_772_951_400;
        assert_eq!(local_time(ts(now + 3600), ts(now), &new_york()), "03:30");
    }

    // ---- grammar ----

    #[test]
    fn every_unit_spelling() {
        let units: [(&[&str], u64); 5] = [
            (&["s", "sec", "secs", "second", "seconds"], 1),
            (&["m", "min", "mins", "minute", "minutes"], 60),
            (&["h", "hr", "hrs", "hour", "hours"], 3600),
            (&["d", "day", "days"], 86_400),
            (&["w", "wk", "wks", "week", "weeks"], 604_800),
        ];
        for (spellings, unit) in units {
            for spelling in spellings {
                for space in ["", " ", "   "] {
                    assert_eq!(
                        secs(&format!("2{space}{spelling}")),
                        Some(Ok(2 * unit)),
                        "{spelling}"
                    );
                }
            }
        }
    }

    #[test]
    fn case_insensitive() {
        assert_eq!(secs("1H30M"), Some(Ok(5400)));
        assert_eq!(secs("1 Hour AND 30 Minutes"), Some(Ok(5400)));
        assert_eq!(secs("2 DAYS"), Some(Ok(172_800)));
    }

    #[test]
    fn every_separator() {
        for text in [
            "1h30m",
            "1h 30m",
            "1h   30m",
            "1h,30m",
            "1h ,30m",
            "1h, 30m",
            "1h , 30m",
            "1h and 30m",
            "1h  and  30m",
            "1h, and 30m",
            "1h , and 30m",
            "1 h, and 30 m",
        ] {
            assert_eq!(secs(text), Some(Ok(5400)), "{text:?}");
        }
        assert_eq!(secs("1d, 2h, 3m and 4s"), Some(Ok(93_784)));
    }

    #[test]
    fn rejected_shapes() {
        for text in [
            "",
            " ",
            "10m,",
            "10m and",
            "10m and ",
            "1hand30m",
            "1h and30m",
            "1hand 30m",
            "1h ,and 30m",
            "1h,and 30m",
            "1h and, 30m",
            "1h,,30m",
            "1h and and 30m",
            "1hr30",
            "10 m4",
            "1d2",
            "10ms",
            "1.h",
            ".5h",
            "1.5.5h",
            "1,5h",
            "+5",
            "-5",
            "5x",
            "5 fortnights",
            "h",
            "1 hour 30",
            "1\th",
            "1\u{a0}h",
            "１h",
            "until",
            "abc",
            "make",
        ] {
            assert_eq!(parse_when(text), None, "{text:?}");
        }
    }

    #[test]
    fn units_in_any_order() {
        assert_eq!(secs("30m1h"), Some(Ok(5400)));
        assert_eq!(secs("4s 3m 2h 1d"), Some(Ok(93_784)));
    }

    #[test]
    fn bare_integers() {
        assert_eq!(secs("1"), Some(Ok(1)));
        assert_eq!(secs("00090"), Some(Ok(90)));
        assert_eq!(secs("000"), Some(Err(WhenError::TooShort)));
        assert_eq!(secs("31536000"), Some(Ok(MAX_SECS)));
        assert_eq!(secs("31536001"), Some(Err(WhenError::TooLong)));
        assert_eq!(secs(&"9".repeat(40)), Some(Err(WhenError::TooLong)));
    }

    #[test]
    fn bounds_are_inclusive_after_rounding() {
        assert_eq!(secs("365d"), Some(Ok(MAX_SECS)));
        assert_eq!(secs("365 days 0.4s"), Some(Ok(MAX_SECS)));
        assert_eq!(secs("365 days 0.5s"), Some(Err(WhenError::TooLong)));
        assert_eq!(secs("365d 1s"), Some(Err(WhenError::TooLong)));
        assert_eq!(secs("364d 24h"), Some(Ok(MAX_SECS)));
        assert_eq!(secs("52w 1d"), Some(Ok(MAX_SECS)));
        assert_eq!(secs("8760h"), Some(Ok(MAX_SECS)));
        assert_eq!(secs("8760.0001h"), Some(Ok(MAX_SECS))); // + 0.36 s
        assert_eq!(secs("8760.0002h"), Some(Err(WhenError::TooLong)));
        assert_eq!(
            secs(&format!("{}d", "9".repeat(30))),
            Some(Err(WhenError::TooLong))
        );
        assert_eq!(secs("0.0s"), Some(Err(WhenError::TooShort)));
        assert_eq!(secs("0m 0s"), Some(Err(WhenError::TooShort)));
    }

    #[test]
    fn rounding_is_exact_across_parts() {
        // 0.0001 min = 0.006 s and 0.494 s sum to exactly 0.5 s.
        assert_eq!(secs("0.0001m 0.494s"), Some(Ok(1)));
        assert_eq!(secs("0.0001m 0.493999s"), Some(Err(WhenError::TooShort)));
        assert_eq!(secs("1.0001h"), Some(Ok(3600))); // 3600.36 s
        assert_eq!(secs("1.00015h"), Some(Ok(3601))); // 3600.54 s
        assert_eq!(
            secs("0.49999999999999999999999999999s"),
            Some(Err(WhenError::TooShort))
        );
        assert_eq!(secs("0.50000000000000000000000000000s"), Some(Ok(1)));
        let tiny = format!("0.{}1m", "0".repeat(60));
        assert_eq!(secs(&format!("{tiny} 0.5s")), Some(Ok(1)));
        assert_eq!(
            secs(&format!("{tiny} 0.4999s")),
            Some(Err(WhenError::TooShort))
        );
        assert_eq!(
            secs("0.99999d 0.99999h 0.99999m 0.99999s"),
            Some(Ok(90_060))
        );
        assert_eq!(secs("2.5s"), Some(Ok(3)));
        assert_eq!(secs("0.25m"), Some(Ok(15)));
        assert_eq!(secs("0.0083333m"), Some(Err(WhenError::TooShort))); // 0.499998 s
        assert_eq!(secs("0.0083334m"), Some(Ok(1))); // 0.500004 s
    }

    // ---- clock times ----

    #[test]
    fn clock_times() {
        let ok = [
            ("until 17:30", clock(17, 30)),
            ("until 7:05", clock(7, 5)),
            ("until 07:05", clock(7, 5)),
            ("UNTIL 0:00", clock(0, 0)),
            ("Until 23:59", clock(23, 59)),
            ("until   9:00", clock(9, 0)),
            ("until 00:00", clock(0, 0)),
            ("until 5pm", clock(17, 0)),
            ("until 5 PM", clock(17, 0)),
            ("until 5:30pm", clock(17, 30)),
            ("until 5:30 pm", clock(17, 30)),
            ("until 12am", clock(0, 0)),
            ("until 12:15am", clock(0, 15)),
            ("until 12pm", clock(12, 0)),
            ("until 11:59pm", clock(23, 59)),
            ("until 9am", clock(9, 0)),
            ("17:30", clock(17, 30)),
            ("5:30pm", clock(17, 30)),
            ("5pm", clock(17, 0)),
            (" until 17:30 ", clock(17, 30)),
        ];
        for (text, expected) in ok {
            assert_eq!(
                parse_when(text),
                Some(Ok(When::Deadline(expected))),
                "{text:?}"
            );
            assert_eq!(parse_time(text), Some(expected), "{text:?}");
        }
        for text in [
            "until 25:00",
            "until 24:00",
            "until 23:60",
            "until 5",
            "until 13pm",
            "until 0am",
            "until 0:30am",
            "until 17:30pm",
            "until 7:5",
            "until 007:05",
            "until 17:300",
            "until",
            "until ",
            "until17:30",
            "until 17.30",
            "until :30",
            "until -1:30",
            "until +1:30",
            "untill 17:30",
            "until noon",
            "until pm",
            "5",
            ":",
            "pm",
        ] {
            assert_eq!(parse_time(text), None, "{text:?}");
            assert!(
                !matches!(parse_when(text), Some(Ok(When::Deadline(_)))),
                "{text:?}"
            );
        }
    }

    #[test]
    fn parts_alone_refuse_the_bare_integer_and_times() {
        assert_eq!(parse_parts("45"), None);
        assert_eq!(parse_parts("45m"), Some(Ok(2700)));
        assert_eq!(parse_parts("until 17:30"), None);
        assert_eq!(parse_parts("5pm"), None);
        assert_eq!(parse_parts("0m"), Some(Err(WhenError::TooShort)));
    }

    // ---- canonical display form ----

    #[test]
    fn canonical_form() {
        let cases: [(u64, &str); 11] = [
            (45, "45s"),
            (600, "10m"),
            (5400, "1h30m"),
            (187_200, "2d4h"),
            (1, "1s"),
            (3600, "1h"),
            (86_400, "1d"),
            (604_800, "7d"),
            (90_061, "1d1h1m1s"),
            (86_401, "1d1s"),
            (MAX_SECS, "365d"),
        ];
        for (n, text) in cases {
            assert_eq!(When::Duration(n).to_string(), text);
        }
        assert_eq!(When::Deadline(clock(17, 30)).to_string(), "until 17:30");
        assert_eq!(When::Deadline(clock(7, 5)).to_string(), "until 07:05");
        assert_eq!(When::Deadline(clock(0, 0)).to_string(), "until 00:00");
    }

    proptest! {
        #[test]
        fn canonical_form_parses_back(n in 1..=MAX_SECS) {
            let when = When::Duration(n);
            prop_assert_eq!(parse_when(&when.to_string()), Some(Ok(when)));
            prop_assert_eq!(parse_parts(&when.to_string()), Some(Ok(n)));
        }

        #[test]
        fn every_clock_parses_back(hour in 0u8..24, minute in 0u8..60) {
            let c = clock(hour, minute);
            prop_assert_eq!(parse_when(&When::Deadline(c).to_string()), Some(Ok(When::Deadline(c))));
            let (h12, pm) = (if hour % 12 == 0 { 12 } else { hour % 12 }, hour >= 12);
            let text = format!("{h12}:{minute:02}{}", if pm { "pm" } else { "am" });
            prop_assert_eq!(parse_time(&text), Some(c));
        }

        #[test]
        fn the_parser_never_panics(text in "\\PC{0,24}") {
            let _ = parse_when(&text);
            let _ = parse_parts(&text);
        }

        /// A resolved clock time is after now, within a day and an hour, and reads back as the
        /// clock time asked for, unless it fell in a gap.
        #[test]
        fn resolve_is_the_next_such_time(now in 1_700_000_000i64..1_900_000_000, hour in 0u8..24, minute in 0u8..60) {
            let tz = new_york();
            let at = resolve(clock(hour, minute), ts(now), &tz).expect("in range");
            let ahead = at.timestamp().as_second() - now;
            prop_assert!((1..=25 * 3600).contains(&ahead), "{}", ahead);
            let gap = at.hour() != i8::try_from(hour).unwrap();
            prop_assert!(gap || at.minute() == i8::try_from(minute).unwrap());
        }
    }

    // ---- the greedy run ----

    #[test]
    fn longest_run_takes_the_longest_valid_prefix() {
        let run = |tokens: &[&str]| longest_run(tokens);
        assert_eq!(
            run(&["1", "hour", "30", "minutes", "make", "-j8"]),
            Some((4, Ok(When::Duration(5400))))
        );
        assert_eq!(run(&["5", "make"]), Some((1, Ok(When::Duration(5)))));
        assert_eq!(
            run(&["10", "m4", "build"]),
            Some((1, Ok(When::Duration(10))))
        );
        assert_eq!(run(&["7z", "a", "x.7z", "dir"]), None);
        assert_eq!(run(&["1hr30", "make"]), None);
        assert_eq!(
            run(&["1h1h"]),
            Some((1, Err(WhenError::Repeated(Unit::Hour))))
        );
        assert_eq!(
            run(&["2h", "1h"]),
            Some((2, Err(WhenError::Repeated(Unit::Hour))))
        );
        assert_eq!(
            run(&["2h", "--", "5s"]),
            Some((1, Ok(When::Duration(7200))))
        );
        assert_eq!(run(&["--", "2h"]), None);
        assert_eq!(run(&["1", "-h"]), Some((1, Ok(When::Duration(1)))));
        assert_eq!(run(&["0", "make"]), Some((1, Err(WhenError::TooShort))));
        assert_eq!(run(&["366", "days"]), Some((2, Err(WhenError::TooLong))));
        assert_eq!(
            run(&["until", "17:30", "make"]),
            Some((2, Ok(When::Deadline(clock(17, 30)))))
        );
        assert_eq!(
            run(&["until", "5:30", "pm", "make"]),
            Some((3, Ok(When::Deadline(clock(17, 30)))))
        );
        assert_eq!(run(&["until", "25:00"]), None);
        assert_eq!(run(&["until"]), None);
        assert_eq!(run(&[]), None);
        assert_eq!(run(&[""]), None);
    }

    #[test]
    fn longest_run_spans_at_most_eight_tokens() {
        let eight = ["1", "d", "and", "1", "h", "and", "1", "m"];
        assert_eq!(longest_run(&eight), Some((8, Ok(When::Duration(90_060)))));
        let nine = ["1", "d", "and", "1", "h", "and", "1", "m", "1s"];
        assert_eq!(longest_run(&nine), Some((8, Ok(When::Duration(90_060)))));
        let ten = ["1", "d", "and", "1", "h", "and", "1", "m", "and", "1s"];
        // "…1 m and" is not a `WHEN`, and the ninth token is out of reach: the run is 8 tokens.
        assert_eq!(longest_run(&ten), Some((8, Ok(When::Duration(90_060)))));
    }

    #[test]
    fn longest_run_stops_at_non_utf8() {
        use std::os::unix::ffi::OsStrExt;
        let tokens = [OsStr::new("10"), OsStr::from_bytes(b"m\xff")];
        assert_eq!(longest_run(&tokens), Some((1, Ok(When::Duration(10)))));
        let tokens = [OsStr::from_bytes(b"\xff")];
        assert_eq!(longest_run(&tokens), None);
    }
}
