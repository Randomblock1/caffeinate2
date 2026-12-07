//! `caffeinate2_core::settings`: `config.toml`, the settings file the menu bar app and `caff`
//! share (`caff -e` reads `[lid_closed]`), with its schema, defaults and template.
//!
//! The file is edited by hand, so reading never fails on a bad value: each value is checked on its
//! own against its serde type, and a bad one is that key's default plus a [`ValueWarning`]; an
//! unknown key is listed and kept. Only a TOML syntax error fails, and then nothing is written
//! ([`save`]). Writes go through `toml_edit`, setting the edited value in place so comments,
//! order and unknown keys survive.

pub mod migrate;
#[cfg(test)]
mod tests;

use std::ffi::OsString;
use std::fmt;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read};
use std::ops::Range;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use jiff::Timestamp;
use jiff::tz::TimeZone;
use serde::Deserialize;
use serde::de::{self, DeserializeOwned, Deserializer, Unexpected, Visitor};
use toml::Spanned;
use toml::de::{DeTable, DeValue, ValueDeserializer};
use toml_edit::{ArrayOfTables, DocumentMut, Item, Table, TableLike, Value};

use crate::attribution::ProgramKey;
use crate::duration;
use caffeinate2_sys::fs::{self as sys_fs, Durability};
use caffeinate2_sys::kind::{self, Kind};

/// What the first write creates, before applying its edit.
pub const TEMPLATE: &str = r#"# caffeinate2 settings, shared by the menu bar app and caff. Edit freely: the menu bar
# applies changes within 2 seconds of saving.

recent = []                      # last Custom… durations, newest first, at most 2 (managed by the menu)

[options]                        # what "Keep Awake" keeps awake
screen_on = false                # Keep Screen On        (-d)
lid_closed = false               # Lid-Closed Mode       (-e, needs the helper)
screen_unlocked = false          # Keep Screen Unlocked  (-u)
plugged_in_only = false          # Only When Plugged In  (-s instead of -i; nothing is held on battery)
disks = false                    # Keep Disks Spinning   (-m)
click_stops_programs = false     # a left click also stops the programs App Watcher keeps running
left_click_opens_menu = false    # a left click opens the menu instead of starting or stopping

[watch]                          # App Watcher
enabled = false                  # Watch Active Apps: programs keeping the Mac awake get Lid-Closed Mode

[lid_closed]                     # limits of every Lid-Closed Mode hold, from the menu bar and caff -e
battery_floor = 15               # 1 to 100, or "off": on battery, stop at or below this percent
sleep_when_hot = true            # at macOS's top heat level, stop so the Mac can sleep
resume = true                    # after a battery or heat stop, resume by itself once allowed

# [[watch.ignore]]                             # programs App Watcher leaves alone
# program = "app:com.tinyspeck.slackmacgap"   # or "cmd:claude"
# name = "Slack"                              # display only
# until = "always"                            # or an RFC 3339 time, e.g. "2026-11-21T21:30:00-06:00"
"#;

/// At most this many `recent` entries are kept.
pub const RECENT_MAX: usize = 2;

/// The environment variable that names another settings file (`caff`, the menu bar app).
pub const CONFIG_ENV: &str = "CAFF_CONFIG";

/// Larger files are refused like a syntax error, so a stray link to a huge file cannot stall the
/// tick.
const MAX_BYTES: u64 = 1 << 20;

/// The whole file, every key at its default when absent or bad.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Config {
    /// Custom… durations as written, newest first, at most [`RECENT_MAX`].
    pub recent: Vec<String>,
    pub options: Options,
    pub watch: Watch,
    pub lid_closed: LidClosedLimits,
    /// Valid `[[watch.ignore]]` entries in file order; bad ones are skipped (and kept in the file).
    pub ignore: Vec<IgnoreRule>,
}

/// `[options]`: what "Keep Awake" keeps awake.
#[expect(
    clippy::struct_excessive_bools,
    reason = "seven independent switches, one per menu item"
)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct Options {
    pub screen_on: bool,
    pub lid_closed: bool,
    pub screen_unlocked: bool,
    pub plugged_in_only: bool,
    pub disks: bool,
    /// Not about what is kept awake: it makes the left click also stop the programs App Watcher
    /// keeps running. It lives here because it is a menu checkbox like the others.
    pub click_stops_programs: bool,
    /// Not about what is kept awake either: the left click opens the menu, as the right click
    /// does, instead of starting or stopping.
    pub left_click_opens_menu: bool,
}

/// One `[options]` key, as the menu edits it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Opt {
    ScreenOn,
    LidClosed,
    ScreenUnlocked,
    PluggedInOnly,
    Disks,
    ClickStopsPrograms,
    LeftClickOpensMenu,
}

impl Opt {
    pub const ALL: [Opt; 7] = [
        Opt::ScreenOn,
        Opt::LidClosed,
        Opt::ScreenUnlocked,
        Opt::PluggedInOnly,
        Opt::Disks,
        Opt::ClickStopsPrograms,
        Opt::LeftClickOpensMenu,
    ];

    /// The key's name in `[options]`.
    #[must_use]
    pub const fn key(self) -> &'static str {
        match self {
            Opt::ScreenOn => "screen_on",
            Opt::LidClosed => "lid_closed",
            Opt::ScreenUnlocked => "screen_unlocked",
            Opt::PluggedInOnly => "plugged_in_only",
            Opt::Disks => "disks",
            Opt::ClickStopsPrograms => "click_stops_programs",
            Opt::LeftClickOpensMenu => "left_click_opens_menu",
        }
    }

    /// The assertion kind the option adds to the tray's session (`caffeinate2_sys::kind`'s
    /// `config_key`), if any. `plugged_in_only` takes system sleep instead of idle sleep, and the
    /// screen options yield while a closed lid sleeps the Mac (the tray's `local_want`).
    #[must_use]
    pub fn kind(self) -> Option<Kind> {
        kind::KINDS
            .iter()
            .find(|k| k.config_key == Some(self.key()))
            .map(|k| k.kind)
    }
}

impl Options {
    #[must_use]
    pub const fn get(self, opt: Opt) -> bool {
        match opt {
            Opt::ScreenOn => self.screen_on,
            Opt::LidClosed => self.lid_closed,
            Opt::ScreenUnlocked => self.screen_unlocked,
            Opt::PluggedInOnly => self.plugged_in_only,
            Opt::Disks => self.disks,
            Opt::ClickStopsPrograms => self.click_stops_programs,
            Opt::LeftClickOpensMenu => self.left_click_opens_menu,
        }
    }

    pub fn set(&mut self, opt: Opt, on: bool) {
        let slot = match opt {
            Opt::ScreenOn => &mut self.screen_on,
            Opt::LidClosed => &mut self.lid_closed,
            Opt::ScreenUnlocked => &mut self.screen_unlocked,
            Opt::PluggedInOnly => &mut self.plugged_in_only,
            Opt::Disks => &mut self.disks,
            Opt::ClickStopsPrograms => &mut self.click_stops_programs,
            Opt::LeftClickOpensMenu => &mut self.left_click_opens_menu,
        };
        *slot = on;
    }
}

/// `[watch]`: App Watcher.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Watch {
    /// Watch Active Apps: every program keeping the Mac awake gets Lid-Closed Mode.
    pub enabled: bool,
}

/// `[lid_closed]`: the limits every Lid-Closed Mode hold carries. Its defaults equal
/// `HoldOptions`'s; clients copy it field by field.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize)]
#[serde(default)]
pub struct LidClosedLimits {
    pub battery_floor: Floor,
    pub sleep_when_hot: bool,
    pub resume: bool,
}

impl Default for LidClosedLimits {
    fn default() -> Self {
        Self {
            battery_floor: Floor::Percent(15),
            sleep_when_hot: true,
            resume: true,
        }
    }
}

/// `battery_floor`: 1 to 100, or `"off"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Floor {
    Off,
    Percent(u8),
}

impl Floor {
    /// The helper's `floor=` value, where 0 means no floor.
    #[must_use]
    pub const fn percent_or_zero(self) -> u8 {
        match self {
            Floor::Off => 0,
            Floor::Percent(p) => p,
        }
    }
}

/// One valid `[[watch.ignore]]` entry.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct IgnoreRule {
    #[serde(deserialize_with = "program_key")]
    pub program: ProgramKey,
    /// Display only.
    #[serde(default)]
    pub name: Option<String>,
    pub until: Until,
}

/// When an ignore rule stops applying.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Until {
    Always,
    /// Unix seconds (whole seconds, rounded down).
    At(i64),
}

impl IgnoreRule {
    /// True while the rule applies: `until = "always"` or `until > now`.
    #[must_use]
    pub fn applies(&self, now_unix: i64) -> bool {
        match self.until {
            Until::Always => true,
            Until::At(t) => t > now_unix,
        }
    }
}

/// A file that parsed, with what was wrong in it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConfigRead {
    pub config: Config,
    /// Known keys with a bad type or value, in file order; each is at its default.
    pub warnings: Vec<ValueWarning>,
    /// Keys the schema does not know, in file order, as dotted paths (`options.foo`,
    /// `watch.ignore[2].foo`, where `[n]` counts entries from 1). They are kept on save.
    pub unknown_keys: Vec<String>,
}

/// A known key with a wrong type or value (caff: `{path}: {key}: {error}; using the default.`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValueWarning {
    /// Dotted path: `lid_closed.battery_floor`, `watch.ignore[1].until`, or a table's name when
    /// the table itself has the wrong type.
    pub key: String,
    /// 1-based line of the bad value.
    pub line: Option<usize>,
    pub error: String,
}

/// The file cannot be used at all: a TOML syntax error, or it cannot be read as UTF-8 text
/// (caff: `{path}: {error}; using the default lid-closed limits.`). Writes are blocked while it
/// lasts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Syntax {
    /// 1-based line, when known.
    pub line: Option<usize>,
    pub msg: String,
}

/// `$CAFF_CONFIG` when it is set and not empty, else `default` (the instance's `config.toml`).
#[must_use]
pub fn config_path(default: &Path) -> PathBuf {
    config_path_from(std::env::var_os(CONFIG_ENV), default)
}

/// [`config_path`] with the variable's value given.
#[must_use]
pub fn config_path_from(var: Option<OsString>, default: &Path) -> PathBuf {
    var.filter(|v| !v.is_empty())
        .map_or_else(|| default.to_owned(), PathBuf::from)
}

// ───────────────────────────── reading ─────────────────────────────

/// What a value must be.
#[derive(Clone, Copy)]
enum Shape {
    /// `ok` checks the value against its serde type; the message says what was expected.
    Value(fn(&Spanned<DeValue<'_>>) -> bool, &'static str),
    Table(&'static [(&'static str, Shape)]),
    /// An array of tables, each needing `required`.
    Entries {
        keys: &'static [(&'static str, Shape)],
        required: &'static [&'static str],
    },
}

fn ok<T: DeserializeOwned>(v: &Spanned<DeValue<'_>>) -> bool {
    T::deserialize(ValueDeserializer::from(v.clone())).is_ok()
}

const BOOL: Shape = Shape::Value(ok::<bool>, "expected true or false");

const OPTIONS: &[(&str, Shape)] = &[
    ("screen_on", BOOL),
    ("lid_closed", BOOL),
    ("screen_unlocked", BOOL),
    ("plugged_in_only", BOOL),
    ("disks", BOOL),
    ("click_stops_programs", BOOL),
    ("left_click_opens_menu", BOOL),
];

const IGNORE: &[(&str, Shape)] = &[
    (
        "program",
        Shape::Value(ok::<Key>, "expected \"app:<bundle id>\" or \"cmd:<name>\""),
    ),
    ("name", Shape::Value(ok::<String>, "expected a string")),
    (
        "until",
        Shape::Value(
            ok::<Until>,
            "expected \"always\" or an RFC 3339 time with an offset",
        ),
    ),
];

const ROOT: &[(&str, Shape)] = &[
    (
        "recent",
        Shape::Value(ok::<Recent>, "expected a list of durations, like [\"45m\"]"),
    ),
    ("options", Shape::Table(OPTIONS)),
    (
        "watch",
        Shape::Table(&[
            ("enabled", BOOL),
            (
                "ignore",
                Shape::Entries {
                    keys: IGNORE,
                    required: &["program", "until"],
                },
            ),
        ]),
    ),
    (
        "lid_closed",
        Shape::Table(&[
            (
                "battery_floor",
                Shape::Value(
                    ok::<Floor>,
                    "expected a whole number from 1 to 100, or \"off\"",
                ),
            ),
            ("sleep_when_hot", BOOL),
            ("resume", BOOL),
        ]),
    ),
];

/// The typed file, deserialized from what [`Checker`] kept, so it cannot fail.
#[derive(Default, Deserialize)]
#[serde(default)]
struct Root {
    recent: Recent,
    options: Options,
    watch: WatchTable,
    lid_closed: LidClosedLimits,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct WatchTable {
    enabled: bool,
    ignore: Vec<IgnoreRule>,
}

/// Parses the text of a settings file.
///
/// # Errors
/// [`Syntax`] when the text is not valid TOML. Bad values and unknown keys are not errors.
pub fn parse(text: &str) -> Result<ConfigRead, Syntax> {
    let doc = DeTable::parse(text).map_err(|e| Syntax {
        line: e.span().map(|s| line_at(text, s.start)),
        msg: e.message().trim().replace('\n', "; "),
    })?;
    let mut checker = Checker {
        text,
        warnings: Vec::new(),
        unknown_keys: Vec::new(),
    };
    let kept = checker.table("", doc.get_ref(), ROOT);
    let root = Root::deserialize(kept).unwrap_or_default();
    let mut recent = root.recent.0;
    recent.truncate(RECENT_MAX);
    Ok(ConfigRead {
        config: Config {
            recent,
            options: root.options,
            watch: Watch {
                enabled: root.watch.enabled,
            },
            lid_closed: root.lid_closed,
            ignore: root.watch.ignore,
        },
        warnings: checker.warnings,
        unknown_keys: checker.unknown_keys,
    })
}

/// Walks the document against [`ROOT`], keeping the good values and noting the rest.
struct Checker<'t> {
    text: &'t str,
    warnings: Vec<ValueWarning>,
    unknown_keys: Vec<String>,
}

impl Checker<'_> {
    fn warn(&mut self, key: String, span: Range<usize>, error: &str) {
        self.warnings.push(ValueWarning {
            key,
            line: Some(line_at(self.text, span.start)),
            error: error.to_owned(),
        });
    }

    fn table(&mut self, at: &str, t: &DeTable<'_>, keys: &[(&str, Shape)]) -> toml::Value {
        let mut kept = toml::Table::new();
        for (key, value) in t {
            let key = key.get_ref().as_ref();
            let path = if at.is_empty() {
                key.to_owned()
            } else {
                format!("{at}.{key}")
            };
            match keys.iter().find(|(k, _)| *k == key) {
                Some((_, shape)) => {
                    if let Some(v) = self.value(&path, value, *shape) {
                        kept.insert(key.to_owned(), v);
                    }
                }
                None => self.unknown_keys.push(path),
            }
        }
        toml::Value::Table(kept)
    }

    fn value(&mut self, path: &str, v: &Spanned<DeValue<'_>>, shape: Shape) -> Option<toml::Value> {
        match (shape, v.get_ref()) {
            (Shape::Value(ok, expected), _) => {
                let good = ok(v)
                    .then(|| toml::Value::deserialize(ValueDeserializer::from(v.clone())).ok())
                    .flatten();
                if good.is_none() {
                    self.warn(path.to_owned(), v.span(), expected);
                }
                good
            }
            (Shape::Table(keys), DeValue::Table(t)) => Some(self.table(path, t, keys)),
            (Shape::Entries { keys, required }, DeValue::Array(entries)) => {
                let mut kept = Vec::new();
                for (n, entry) in (1..).zip(entries.iter()) {
                    let at = format!("{path}[{n}]");
                    let DeValue::Table(t) = entry.get_ref() else {
                        self.warn(at, entry.span(), "expected a table");
                        continue;
                    };
                    let toml::Value::Table(good) = self.table(&at, t, keys) else {
                        continue;
                    };
                    let mut complete = true;
                    for key in required {
                        if !good.contains_key(*key) {
                            complete = false;
                            if !t.iter().any(|(k, _)| k.get_ref() == key) {
                                self.warn(format!("{at}.{key}"), entry.span(), "missing");
                            }
                        }
                    }
                    if complete {
                        kept.push(toml::Value::Table(good));
                    }
                }
                Some(toml::Value::Array(kept))
            }
            (Shape::Table(_), _) => {
                self.warn(path.to_owned(), v.span(), "expected a table");
                None
            }
            (Shape::Entries { .. }, _) => {
                self.warn(
                    path.to_owned(),
                    v.span(),
                    "expected [[watch.ignore]] tables",
                );
                None
            }
        }
    }
}

/// `recent`: each entry must be what Custom… accepts as a duration. One bad entry makes the
/// whole list bad.
#[derive(Default)]
struct Recent(Vec<String>);

impl<'de> Deserialize<'de> for Recent {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let list = Vec::<String>::deserialize(d)?;
        match list
            .iter()
            .find(|s| !matches!(duration::parse_parts(s), Some(Ok(_))))
        {
            Some(bad) => Err(de::Error::invalid_value(
                Unexpected::Str(bad),
                &"a duration",
            )),
            None => Ok(Recent(list)),
        }
    }
}

/// A `program` string.
struct Key(ProgramKey);

impl<'de> Deserialize<'de> for Key {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        ProgramKey::parse(&s)
            .map(Key)
            .ok_or_else(|| de::Error::invalid_value(Unexpected::Str(&s), &"app:… or cmd:…"))
    }
}

fn program_key<'de, D: Deserializer<'de>>(d: D) -> Result<ProgramKey, D::Error> {
    Key::deserialize(d).map(|k| k.0)
}

impl<'de> Deserialize<'de> for Floor {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl Visitor<'_> for V {
            type Value = Floor;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("1 to 100 or \"off\"")
            }
            fn visit_str<E: de::Error>(self, s: &str) -> Result<Floor, E> {
                match s {
                    "off" => Ok(Floor::Off),
                    _ => Err(E::invalid_value(Unexpected::Str(s), &self)),
                }
            }
            fn visit_i64<E: de::Error>(self, n: i64) -> Result<Floor, E> {
                u8::try_from(n)
                    .ok()
                    .filter(|p| (1..=100).contains(p))
                    .map(Floor::Percent)
                    .ok_or_else(|| E::invalid_value(Unexpected::Signed(n), &self))
            }
        }
        d.deserialize_any(V)
    }
}

/// `"always"`, or a time with a UTC offset: an RFC 3339 string or the same as a TOML datetime.
impl<'de> Deserialize<'de> for Until {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Until;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("\"always\" or a time with an offset")
            }
            fn visit_str<E: de::Error>(self, s: &str) -> Result<Until, E> {
                if s == "always" {
                    return Ok(Until::Always);
                }
                s.parse::<Timestamp>()
                    .map(|t| Until::At(t.as_second()))
                    .map_err(|_| E::invalid_value(Unexpected::Str(s), &self))
            }
            fn visit_map<A: de::MapAccess<'de>>(self, map: A) -> Result<Until, A::Error> {
                let dt =
                    toml::value::Datetime::deserialize(de::value::MapAccessDeserializer::new(map))?;
                self.visit_str(&dt.to_string())
            }
        }
        d.deserialize_any(V)
    }
}

/// Reads and parses the file at `path`. A missing file is all defaults.
///
/// # Errors
/// [`Syntax`] for a syntax error, and also when the file exists but cannot be read, is not a
/// regular file, is over 1 MiB or is not UTF-8, so that nothing overwrites it.
pub fn read(path: &Path) -> Result<ConfigRead, Syntax> {
    match read_text(path)? {
        Some(text) => parse(&text),
        None => Ok(ConfigRead::default()),
    }
}

/// The text at `path` (through any symlinks), `None` when nothing is there. The checks are made
/// on the opened file, so a swap between check and read cannot slip past them, and a FIFO never
/// blocks the open.
pub(crate) fn read_text(path: &Path) -> Result<Option<String>, Syntax> {
    let error = |msg: String| Syntax { line: None, msg };
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
    {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(error(format!("cannot read the file: {e}"))),
    };
    let meta = file
        .metadata()
        .map_err(|e| error(format!("cannot read the file: {e}")))?;
    if !meta.is_file() {
        return Err(error("not a regular file".to_owned()));
    }
    let mut bytes = Vec::new();
    File::take(file, MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| error(format!("cannot read the file: {e}")))?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(error("the file is larger than 1 MiB".to_owned()));
    }
    String::from_utf8(bytes).map(Some).map_err(|e| {
        let valid = &e.as_bytes()[..e.utf8_error().valid_up_to()];
        Syntax {
            line: Some(String::from_utf8_lossy(valid).matches('\n').count() + 1),
            msg: "the file is not UTF-8 text".to_owned(),
        }
    })
}

fn line_at(text: &str, offset: usize) -> usize {
    let end = text.floor_char_boundary(offset.min(text.len()));
    text[..end].matches('\n').count() + 1
}

// ───────────────────────────── writing ─────────────────────────────

/// One change from the menu, which writes `[options]`, `watch.enabled`, `recent` and
/// `[[watch.ignore]]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigEdit {
    SetOption(Opt, bool),
    SetWatch(bool),
    /// Replaces `recent`; the caller orders, deduplicates and trims it.
    SetRecent(Vec<String>),
    /// Adds the rule, or updates the program's first rule and removes its others. A timed
    /// `until` is written as local time in the writer's zone (`2026-11-21T21:30:00-06:00`).
    Ignore(IgnoreRule),
    /// Removes every rule for the program.
    Unignore(ProgramKey),
    /// `lid_closed.battery_floor`.
    SetBatteryFloor(Floor),
    /// `lid_closed.sleep_when_hot`.
    SetSleepWhenHot(bool),
    /// `lid_closed.resume`.
    SetResume(bool),
}

/// Why [`save`] wrote nothing.
#[derive(Debug)]
pub enum SaveError {
    /// The file on disk no longer parses (or cannot be read): writes are blocked.
    Blocked(Syntax),
    /// The write itself failed.
    Io(io::Error),
}

impl fmt::Display for SaveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SaveError::Blocked(s) => match s.line {
                Some(line) => write!(f, "line {line}: {}", s.msg),
                None => f.write_str(&s.msg),
            },
            SaveError::Io(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for SaveError {}

/// Applies `edits` in order to the file's current text (`None`: no file yet, so the
/// [`TEMPLATE`]), and removes ignore rules expired at `now_unix`. Everything else is kept.
///
/// # Errors
/// [`Syntax`] when `current` does not parse; nothing may be written then.
pub fn apply(
    current: Option<&str>,
    edits: &[ConfigEdit],
    now_unix: i64,
    zone: &TimeZone,
) -> Result<String, Syntax> {
    let text = current.unwrap_or(TEMPLATE);
    parse(text)?;
    let mut doc: DocumentMut = text.parse().map_err(|e: toml_edit::TomlError| Syntax {
        line: e.span().map(|s| line_at(text, s.start)),
        msg: e.message().trim().replace('\n', "; "),
    })?;
    for edit in edits {
        match edit {
            ConfigEdit::SetOption(opt, on) => set(table(&mut doc, "options"), opt.key(), *on),
            ConfigEdit::SetWatch(on) => set(table(&mut doc, "watch"), "enabled", *on),
            ConfigEdit::SetRecent(recent) => {
                set(
                    doc.as_table_mut(),
                    "recent",
                    recent.iter().collect::<toml_edit::Array>(),
                );
            }
            ConfigEdit::Ignore(rule) => ignore(&mut doc, rule, zone),
            ConfigEdit::Unignore(key) => retain_rules(&mut doc, |t| !is_rule_for(t, key)),
            ConfigEdit::SetBatteryFloor(floor) => {
                let limits = table(&mut doc, "lid_closed");
                match floor {
                    Floor::Off => set(limits, "battery_floor", "off"),
                    Floor::Percent(p) => set(limits, "battery_floor", i64::from(*p)),
                }
            }
            ConfigEdit::SetSleepWhenHot(on) => {
                set(table(&mut doc, "lid_closed"), "sleep_when_hot", *on);
            }
            ConfigEdit::SetResume(on) => set(table(&mut doc, "lid_closed"), "resume", *on),
        }
    }
    retain_rules(&mut doc, |t| match until_of(t) {
        Some(Until::At(at)) => at > now_unix,
        _ => true,
    });
    Ok(doc.to_string())
}

/// The menu's write: re-reads the file, applies `edits` and replaces the file atomically
/// (through any chain of symlinks, so a link stays a link). Writes nothing if the file no
/// longer parses.
///
/// # Errors
/// [`SaveError::Blocked`] when the file on disk does not parse or cannot be read;
/// [`SaveError::Io`] when writing fails.
pub fn save(
    path: &Path,
    edits: &[ConfigEdit],
    now_unix: i64,
    zone: &TimeZone,
) -> Result<(), SaveError> {
    let current = read_text(path).map_err(SaveError::Blocked)?;
    let text = apply(current.as_deref(), edits, now_unix, zone).map_err(SaveError::Blocked)?;
    write(path, &text).map_err(SaveError::Io)
}

// ───────────────────────────── single keys (`caff config`) ─────────────────────────────

/// The keys `caff config get` and `set` address: every single value of the schema but `recent`
/// and the `[[watch.ignore]]` entries, which the menu manages.
pub const KEYS: [&str; 11] = [
    "options.screen_on",
    "options.lid_closed",
    "options.screen_unlocked",
    "options.plugged_in_only",
    "options.disks",
    "options.click_stops_programs",
    "options.left_click_opens_menu",
    "watch.enabled",
    "lid_closed.battery_floor",
    "lid_closed.sleep_when_hot",
    "lid_closed.resume",
];

/// The value of `key` (one of [`KEYS`]) in `config`, written as TOML writes it: `true`, `15`,
/// `"off"`. `None` for any other key.
#[must_use]
pub fn value_of(config: &Config, key: &str) -> Option<String> {
    let flag = |on: bool| on.to_string();
    Some(match key {
        "watch.enabled" => flag(config.watch.enabled),
        "lid_closed.battery_floor" => match config.lid_closed.battery_floor {
            Floor::Off => "\"off\"".to_owned(),
            Floor::Percent(p) => p.to_string(),
        },
        "lid_closed.sleep_when_hot" => flag(config.lid_closed.sleep_when_hot),
        "lid_closed.resume" => flag(config.lid_closed.resume),
        _ => {
            let name = key.strip_prefix("options.")?;
            let opt = Opt::ALL.into_iter().find(|o| o.key() == name)?;
            flag(config.options.get(opt))
        }
    })
}

/// Why [`set_value`] wrote nothing.
#[derive(Debug)]
pub enum SetError {
    /// Not one of [`KEYS`].
    UnknownKey,
    /// The value is not one the key takes; what it takes.
    BadValue(String),
    /// The file on disk does not parse or cannot be read: writes are blocked.
    Blocked(Syntax),
    /// The write itself failed.
    Io(io::Error),
}

impl fmt::Display for SetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SetError::UnknownKey => {
                write!(f, "unknown key; the keys are {}", KEYS.join(", "))
            }
            SetError::BadValue(what) => f.write_str(what),
            SetError::Blocked(s) => SaveError::Blocked(s.clone()).fmt(f),
            SetError::Io(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for SetError {}

/// The text of `current` (`None`: the [`TEMPLATE`]) with `key` set to `value`, which is read as a
/// TOML value (`true`, `20`, `"off"`) or else taken as a string (`off`). The comments, order and
/// unknown keys are kept.
///
/// # Errors
/// [`SetError::UnknownKey`], [`SetError::BadValue`] when the key would be at its default with a
/// warning, [`SetError::Blocked`] when `current` does not parse.
pub fn with_value(current: Option<&str>, key: &str, value: &str) -> Result<String, SetError> {
    let Some((table_name, leaf)) = key.split_once('.').filter(|_| KEYS.contains(&key)) else {
        return Err(SetError::UnknownKey);
    };
    let text = current.unwrap_or(TEMPLATE);
    parse(text).map_err(SetError::Blocked)?;
    let mut doc: DocumentMut = text.parse().map_err(|e: toml_edit::TomlError| {
        SetError::Blocked(Syntax {
            line: e.span().map(|s| line_at(text, s.start)),
            msg: e.message().trim().replace('\n', "; "),
        })
    })?;
    let value = value.trim();
    let value = value
        .parse::<Value>()
        .unwrap_or_else(|_| Value::from(value));
    set(table(&mut doc, table_name), leaf, value);
    let out = doc.to_string();
    let read = parse(&out).map_err(SetError::Blocked)?;
    match read.warnings.into_iter().find(|w| w.key == key) {
        Some(w) => Err(SetError::BadValue(w.error)),
        None => Ok(out),
    }
}

/// `caff config set`: re-reads the file at `path`, sets `key` as [`with_value`] does and
/// replaces the file atomically, through any symlinks. A missing file starts from the
/// [`TEMPLATE`].
///
/// # Errors
/// As [`with_value`], and [`SetError::Io`] when writing fails.
pub fn set_value(path: &Path, key: &str, value: &str) -> Result<(), SetError> {
    let current = read_text(path).map_err(SetError::Blocked)?;
    let text = with_value(current.as_deref(), key, value)?;
    write(path, &text).map_err(SetError::Io)
}

/// `caff config init`: writes the [`TEMPLATE`] at `path` unless something is there. `Ok(false)`
/// when a file already exists.
///
/// # Errors
/// The write's error.
pub fn init(path: &Path) -> io::Result<bool> {
    if fs::symlink_metadata(path).is_ok() {
        return Ok(false);
    }
    write(path, TEMPLATE)?;
    Ok(true)
}

fn ok_str<T: DeserializeOwned>(s: &str) -> Option<T> {
    T::deserialize(de::value::StrDeserializer::<de::value::Error>::new(s)).ok()
}

/// The table `name` at the root; one of the wrong type is the edited key's own bad value, so it
/// is replaced.
fn table<'d>(doc: &'d mut DocumentMut, name: &str) -> &'d mut dyn TableLike {
    let root = doc.as_table_mut();
    if !root.get(name).is_some_and(Item::is_table_like) {
        root.insert(name, Item::Table(Table::new()));
    }
    let item = &mut root[name];
    if let Some(t) = item.as_table_mut() {
        t.set_implicit(false);
    }
    item.as_table_like_mut()
        .unwrap_or_else(|| unreachable!("a table was just put there"))
}

/// Sets `t.key`, keeping the old value's comment and, when there is room, its column.
fn set(t: &mut dyn TableLike, key: &str, value: impl Into<Value>) {
    let mut value: Value = value.into();
    match t.get_mut(key) {
        Some(Item::Value(old)) => {
            let mut decor = old.decor().clone();
            let suffix = decor.suffix().and_then(|s| s.as_str()).unwrap_or("");
            let comment = suffix.trim_start_matches(' ');
            if comment.starts_with('#') {
                let bare = |v: &Value| v.clone().decorated("", "").to_string().chars().count();
                let pad = (suffix.len() - comment.len() + bare(old)).saturating_sub(bare(&value));
                decor.set_suffix(format!("{}{comment}", " ".repeat(pad.max(1))));
            }
            *value.decor_mut() = decor;
            *old = value;
        }
        Some(slot) => *slot = Item::Value(value),
        None => {
            t.insert(key, Item::Value(value));
        }
    }
}

fn is_rule_for(t: &dyn TableLike, key: &ProgramKey) -> bool {
    t.get("program").and_then(Item::as_str) == Some(key.as_str())
}

fn until_of(t: &dyn TableLike) -> Option<Until> {
    let item = t.get("until")?;
    match (item.as_str(), item.as_datetime()) {
        (Some(s), _) => ok_str(s),
        (None, Some(dt)) => ok_str(&dt.to_string()),
        (None, None) => None,
    }
}

fn ignore(doc: &mut DocumentMut, rule: &IgnoreRule, zone: &TimeZone) {
    let until = match rule.until {
        Until::Always => "always".to_owned(),
        Until::At(t) => local_rfc3339(t, zone),
    };
    let mut seen = false;
    let program = &rule.program;
    retain_rules(doc, |t| {
        !is_rule_for(t, program) || !std::mem::replace(&mut seen, true)
    });
    let update = |t: &mut dyn TableLike| {
        if let Some(name) = &rule.name {
            set(t, "name", name.as_str());
        }
        set(t, "until", until.as_str());
    };
    let mut new = toml_edit::InlineTable::new();
    new.insert("program", program.as_str().into());
    update(&mut new);
    match rules(doc) {
        Some(Item::ArrayOfTables(a)) => {
            let found = a.iter_mut().find(|t| is_rule_for(&**t, program));
            match found {
                Some(t) => update(t),
                None => a.push(new.into_table()),
            }
        }
        Some(Item::Value(Value::Array(a))) => {
            let found = a
                .iter_mut()
                .filter_map(Value::as_inline_table_mut)
                .find(|t| is_rule_for(&**t, program));
            match found {
                Some(t) => update(t),
                None => a.push(new),
            }
        }
        _ => {
            let mut a = ArrayOfTables::new();
            a.push(new.into_table());
            table(doc, "watch").insert("ignore", Item::ArrayOfTables(a));
        }
    }
}

/// The `watch.ignore` item, if there is one.
fn rules(doc: &mut DocumentMut) -> Option<&mut Item> {
    doc.get_mut("watch")
        .and_then(Item::as_table_like_mut)
        .and_then(|w| w.get_mut("ignore"))
}

/// Keeps the `[[watch.ignore]]` entries (or inline ones) for which `keep` is true.
fn retain_rules(doc: &mut DocumentMut, mut keep: impl FnMut(&dyn TableLike) -> bool) {
    match rules(doc) {
        Some(Item::ArrayOfTables(a)) => a.retain(|t| keep(t)),
        Some(Item::Value(Value::Array(a))) => {
            a.retain(|v| v.as_inline_table().is_none_or(|t| keep(t)));
        }
        _ => {}
    }
}

/// `YYYY-MM-DDTHH:MM:SS±HH:MM` in `zone`, or with `Z` when the zone's offset then is not whole
/// minutes; the instant is exact either way, clamped to what jiff can represent.
fn local_rfc3339(unix: i64, zone: &TimeZone) -> String {
    let t = Timestamp::from_second(unix).unwrap_or(if unix < 0 {
        Timestamp::MIN
    } else {
        Timestamp::MAX
    });
    let zone = if zone.to_offset(t).seconds() % 60 == 0 {
        zone.clone()
    } else {
        TimeZone::UTC
    };
    let at = t.to_zoned_datetime(zone);
    if at.offset().seconds() == 0 {
        at.strftime("%Y-%m-%dT%H:%M:%SZ").to_string()
    } else {
        at.strftime("%Y-%m-%dT%H:%M:%S%:z").to_string()
    }
}

/// Writes `text` atomically to the file `path` names, following a chain of symlinks (dangling
/// ones too) to their end so links stay links. The directory is created as needed.
fn write(path: &Path, text: &str) -> io::Result<()> {
    let target = resolve(path);
    let dir = target
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    if !dir.exists() {
        DirBuilder::new().recursive(true).mode(0o755).create(dir)?;
    }
    let mode = fs::metadata(&target).map_or(0o644, |m| m.permissions().mode() & 0o7777);
    sys_fs::atomic_write(&target, text.as_bytes(), mode, Durability::File)
}

/// The end of the symlink chain at `path`, stopping after 32 links (the kernel's limit).
fn resolve(path: &Path) -> PathBuf {
    let mut at = path.to_path_buf();
    for _ in 0..32 {
        match fs::read_link(&at) {
            Ok(link) => at = at.parent().map_or(link.clone(), |p| p.join(&link)),
            Err(_) => break,
        }
    }
    at
}
