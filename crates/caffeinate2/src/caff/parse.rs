//! `parse_caff(argv)`: subcommands go straight to clap ([`super::cli`]); a run is first split by
//! hand into options, the greedy `WHEN` and the command, because clap cannot express "options may
//! follow `WHEN`, and the first other operand starts a command that keeps its own options". The
//! split hands clap `OPTIONS WHEN… -- COMMAND…`, so clap still validates every option, and
//! the result becomes a [`Plan`]. Pure.

use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt;

use clap::error::ErrorKind;
use clap::{CommandFactory, FromArgMatches};

use super::cli::{
    Cli, ConfigAction, Global, HelperAction, ListArgs, MenuBarAction, RunOpts, SESSION,
    SUBCOMMANDS, StartArgs, StatusArgs, StopArgs, Sub,
};
use caffeinate2_core::duration::{self, When, WhenError};
use caffeinate2_core::settings::{Floor, LidClosedLimits};
use caffeinate2_sys::kind::{self, Kind};

/// What `argv` asks for, with the options every subcommand takes.
#[derive(Debug, Clone)]
pub struct Parsed {
    pub global: Global,
    pub action: Action,
}

/// One action of `caff`.
#[derive(Debug, Clone)]
pub enum Action {
    /// Keep awake in the foreground (no subcommand).
    Run(Plan),
    Status(StatusArgs),
    /// `caff start`: a plan without a command, run detached.
    Start(Plan),
    Stop(StopArgs),
    List(ListArgs),
    Config(ConfigAction),
    Helper(HelperAction),
    MenuBar(MenuBarAction),
    /// The detached process of `caff start`.
    Session(Plan),
}

/// The kind flags, one field per flag: `-i`, `-d`, `-m`, `-s`, `-u` and `-e`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "one per independent kind flag"
)]
pub struct Kinds {
    pub idle: bool,
    pub display: bool,
    pub disk: bool,
    pub system: bool,
    pub user: bool,
    pub lid_closed: bool,
}

impl Kinds {
    /// The IOKit assertions to take: the flags given, or `IdleSystemSleep` when none of
    /// `-d -i -m -s -u -e` is (`-e` alone takes none; it does not imply `-i`), in
    /// [`kind::CAFF_ORDER`].
    #[must_use]
    pub fn iokit(self) -> Vec<Kind> {
        let none = !(self.idle || self.display || self.disk || self.system || self.user);
        kind::CAFF_ORDER
            .into_iter()
            .filter(|&k| self.get(k) || (k == Kind::IdleSystemSleep && none && !self.lid_closed))
            .collect()
    }

    /// Whether the flag of `kind` was given.
    #[must_use]
    pub fn get(self, kind: Kind) -> bool {
        match kind {
            Kind::IdleSystemSleep => self.idle,
            Kind::IdleDisplaySleep => self.display,
            Kind::DiskIdle => self.disk,
            Kind::SystemSleep => self.system,
            Kind::UserActive => self.user,
            _ => false,
        }
    }
}

/// The run's overrides of the `[lid_closed]` limits.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LimitFlags {
    /// `--battery-floor`.
    pub battery_floor: Option<Floor>,
    /// `--no-thermal-limit`.
    pub no_thermal_limit: bool,
    /// `--resume`.
    pub resume: bool,
    /// `--no-resume`.
    pub no_resume: bool,
}

impl LimitFlags {
    /// `base` (the settings file's limits) with these overrides applied.
    #[must_use]
    pub fn apply(self, base: LidClosedLimits) -> LidClosedLimits {
        LidClosedLimits {
            battery_floor: self.battery_floor.unwrap_or(base.battery_floor),
            sleep_when_hot: base.sleep_when_hot && !self.no_thermal_limit,
            resume: (base.resume || self.resume) && !self.no_resume,
        }
    }
}

/// A run: what to hold, for how long, and what to run or wait for.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Plan {
    pub kinds: Kinds,
    pub limits: LimitFlags,
    /// `WHEN`, positional or `-t`.
    pub when: Option<When>,
    /// `-w PID`.
    pub wait: Option<i32>,
    /// The command and its arguments, byte-exact; `None` is mode N.
    pub command: Option<Vec<OsString>>,
    /// `-c`: `command` is a script for `/bin/sh -c`, its words joined by spaces.
    pub shell: bool,
    /// `-q`: no banner and no notices.
    pub quiet: bool,
}

impl Plan {
    /// The argv to spawn: the command, or `/bin/sh -c` and the joined words under `-c`.
    #[must_use]
    pub fn argv(&self) -> Option<Vec<OsString>> {
        let cmd = self.command.as_ref()?;
        if !self.shell {
            return Some(cmd.clone());
        }
        Some(vec![
            OsString::from("/bin/sh"),
            OsString::from("-c"),
            join(cmd),
        ])
    }
}

/// `words` joined by single spaces, byte-exact.
fn join(words: &[OsString]) -> OsString {
    let mut out = Vec::new();
    for (n, w) in words.iter().enumerate() {
        if n > 0 {
            out.push(b' ');
        }
        out.extend_from_slice(w.as_bytes());
    }
    <OsString as std::os::unix::ffi::OsStringExt>::from_vec(out)
}

/// A usage error that clap cannot see: the meaning of `WHEN`, `-t` and `-w` together.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Usage {
    NotADuration(String),
    TooShort,
    TooLong,
    /// A unit given twice in one `WHEN` (`1h 1h`), by its name in words.
    RepeatedUnit(&'static str),
    NotATime(String),
    /// `WHEN` given twice (`-t` and a positional one, or two positional runs).
    TwoDurations,
    WaitWithCommand,
    /// `-t VALUE` followed by a word that would lengthen the duration (`-t 5 s`).
    TimeoutTakesOne {
        value: String,
        next: String,
    },
}

impl Usage {
    /// The message after clap's `error: `.
    #[must_use]
    pub fn text(&self) -> String {
        match self {
            Usage::NotADuration(text) => format!(
                "'{text}' is not a duration; durations look like 90, 45s, 10m, 1h30m, \"1 hour \
                 30 minutes\", until 17:30 or until 5pm"
            ),
            Usage::TooShort => "the duration must be at least 1 second (leave it out to keep \
                                awake until stopped)"
                .to_owned(),
            Usage::TooLong => "the duration is too long (the limit is 365 days)".to_owned(),
            Usage::RepeatedUnit(unit) => {
                format!(
                    "the duration gives {unit} twice: give each unit once (1h30m, not 1h 1h), or \
                     put -- before a command whose name looks like a duration"
                )
            }
            Usage::NotATime(text) => {
                format!("'{text}' is not a time; use a time such as until 17:30 or until 5:30pm")
            }
            Usage::TwoDurations => "a duration was given twice (put -- before a command whose \
                                    name looks like a duration)"
                .to_owned(),
            Usage::WaitWithCommand => {
                "-w cannot be used with a command (caff already waits for the command)".to_owned()
            }
            Usage::TimeoutTakesOne { value, next } => format!(
                "-t takes one value, so '{next}' after '-t {value}' is ambiguous: quote a longer \
                 duration (-t '{value} {next}') or put -- before the command (-t {value} -- \
                 {next})"
            ),
        }
    }

    fn into_error(self) -> clap::Error {
        Cli::command().error(ErrorKind::ValueValidation, self.text())
    }
}

/// Parses `caff`'s argv (argv\[0\] included). `Err` is clap's error, which is also how help and
/// the version are shown: print it and exit with its code.
///
/// # Errors
/// A usage error (exit 2), or `--help` / `--version` (exit 0).
pub fn parse_caff(argv: &[OsString]) -> Result<Parsed, clap::Error> {
    let rest = argv.get(1..).unwrap_or_default();
    let mut session = false;
    let words = if let Some(at) = subcommand_at(rest) {
        // clap takes global options after the subcommand only, since run options before it
        // would make the word a `WHEN` or a command.
        session = rest[at] == SESSION;
        let word = if session {
            "start".into()
        } else {
            rest[at].clone()
        };
        let mut words = vec![word];
        words.extend_from_slice(&rest[..at]);
        words.extend_from_slice(&rest[at + 1..]);
        words
    } else {
        split(rest).map_err(Usage::into_error)?
    };
    let mut cmd = Cli::command();
    let argv0 = argv.first().cloned().unwrap_or_else(|| "caff".into());
    let mut matches = cmd.try_get_matches_from_mut(std::iter::once(argv0).chain(words))?;
    let cli = Cli::from_arg_matches_mut(&mut matches)?;
    let quiet = cli.global.quiet;
    let action = match cli.sub {
        None => {
            let run = cli.run;
            let mut plan = plan(&run.opts, &run.when).map_err(Usage::into_error)?;
            plan.command = (!run.command.is_empty()).then_some(run.command);
            plan.shell = run.shell;
            if plan.wait.is_some() && plan.command.is_some() {
                return Err(Usage::WaitWithCommand.into_error());
            }
            plan.quiet = quiet;
            Action::Run(plan)
        }
        Some(Sub::Status(a)) => Action::Status(a),
        Some(Sub::Start(a)) if session => Action::Session(start_plan(&a, true)?),
        Some(Sub::Start(a)) => Action::Start(start_plan(&a, quiet)?),
        Some(Sub::Stop(a)) => Action::Stop(a),
        Some(Sub::List(a)) => Action::List(a),
        Some(Sub::Config { action }) => Action::Config(action),
        Some(Sub::Helper { action }) => Action::Helper(action),
        Some(Sub::MenuBar { action }) => Action::MenuBar(action),
    };
    Ok(Parsed {
        global: cli.global,
        action,
    })
}

fn start_plan(a: &StartArgs, quiet: bool) -> Result<Plan, clap::Error> {
    let mut plan = plan(&a.opts, &a.when).map_err(Usage::into_error)?;
    plan.quiet = quiet;
    Ok(plan)
}

/// Where the first word after `caff`'s global options is, when it names a subcommand.
#[must_use]
pub fn subcommand_at(rest: &[OsString]) -> Option<usize> {
    let mut i = 0;
    while let Some(arg) = rest.get(i) {
        match arg.as_bytes() {
            b"-q" | b"--quiet" => i += 1,
            b"--config" | b"--log-level" | b"--instance-dir" => i += 2,
            a if a.starts_with(b"--config=")
                || a.starts_with(b"--log-level=")
                || a.starts_with(b"--instance-dir=") =>
            {
                i += 1;
            }
            a => {
                return (SUBCOMMANDS.iter().any(|s| s.as_bytes() == a) || a == SESSION.as_bytes())
                    .then_some(i);
            }
        }
    }
    None
}

/// The run's options as clap knows them: which short and long names take a value.
struct ValueOptions {
    shorts: Vec<char>,
    longs: Vec<String>,
}

impl ValueOptions {
    fn of_cli() -> ValueOptions {
        let cmd = Cli::command();
        let mut out = ValueOptions {
            shorts: Vec::new(),
            longs: Vec::new(),
        };
        for arg in cmd.get_arguments() {
            if arg.is_positional() || !arg.get_action().takes_values() {
                continue;
            }
            out.shorts
                .extend(arg.get_short_and_visible_aliases().unwrap_or_default());
            out.shorts
                .extend(arg.get_all_short_aliases().unwrap_or_default());
            out.longs.extend(
                arg.get_long_and_visible_aliases()
                    .unwrap_or_default()
                    .into_iter()
                    .map(str::to_owned),
            );
            out.longs.extend(
                arg.get_all_aliases()
                    .unwrap_or_default()
                    .into_iter()
                    .map(str::to_owned),
            );
        }
        out
    }

    fn short(&self, c: u8) -> bool {
        self.shorts.contains(&char::from(c))
    }

    fn long(&self, name: &[u8]) -> bool {
        self.longs.iter().any(|l| l.as_bytes() == name)
    }
}

/// Splits a run's arguments into what clap gets: the options in order (each with its value), the
/// greedy `WHEN` run, then `--` and the command. `WHEN` may begin only at the first operand; the
/// first operand that is not part of it starts the command, whose own options pass through.
fn split(rest: &[OsString]) -> Result<Vec<OsString>, Usage> {
    let values = ValueOptions::of_cli();
    let mut opts: Vec<OsString> = Vec::new();
    let mut when: Vec<OsString> = Vec::new();
    let mut command: Option<&[OsString]> = None;
    // `-t`'s value and the index of the argument after it.
    let mut timeout: Option<(OsString, usize)> = None;
    let mut operand_seen = false;
    let mut i = 0;
    while let Some(arg) = rest.get(i) {
        let bytes = arg.as_bytes();
        if bytes == b"--" {
            command = Some(&rest[i + 1..]);
            break;
        }
        if let Some(long) = bytes.strip_prefix(b"--") {
            opts.push(arg.clone());
            let (name, value) = match long.iter().position(|&b| b == b'=') {
                Some(at) => (&long[..at], Some(OsStr::from_bytes(&long[at + 1..]))),
                None => (long, None),
            };
            let mut next = i + 1;
            let value = match value {
                Some(v) => Some(v.to_owned()),
                None if values.long(name) => rest.get(i + 1).map(|v| {
                    opts.push(v.clone());
                    next = i + 2;
                    v.clone()
                }),
                None => None,
            };
            if name == b"timeout"
                && let Some(v) = value
            {
                timeout = Some((v, next));
            }
            i = next;
            continue;
        }
        if bytes.len() > 1 && bytes[0] == b'-' {
            opts.push(arg.clone());
            let mut next = i + 1;
            for (at, &c) in bytes.iter().enumerate().skip(1) {
                if !values.short(c) {
                    continue;
                }
                let value = if at + 1 < bytes.len() {
                    Some(OsStr::from_bytes(&bytes[at + 1..]).to_owned())
                } else {
                    rest.get(i + 1).map(|v| {
                        opts.push(v.clone());
                        next = i + 2;
                        v.clone()
                    })
                };
                if c == b't'
                    && let Some(v) = value
                {
                    timeout = Some((v, next));
                }
                break;
            }
            i = next;
            continue;
        }
        // An operand.
        if let Some((value, after)) = &timeout
            && *after == i
            && !operand_seen
        {
            let pair = [value.as_os_str(), arg.as_os_str()];
            if duration::longest_run(&pair).is_some_and(|(n, _)| n == 2) {
                return Err(Usage::TimeoutTakesOne {
                    value: lossy(value),
                    next: lossy(arg),
                });
            }
        }
        if operand_seen {
            command = Some(&rest[i..]);
            break;
        }
        operand_seen = true;
        match duration::longest_run(&rest[i..]) {
            Some(_) if timeout.is_some() => return Err(Usage::TwoDurations),
            Some((n, _)) => {
                when.extend_from_slice(&rest[i..i + n]);
                i += n;
            }
            None if is_until(arg) => return Err(not_a_time(&rest[i..])),
            None => {
                command = Some(&rest[i..]);
                break;
            }
        }
    }
    let mut out = opts;
    out.extend(when);
    if let Some(cmd) = command {
        out.push("--".into());
        out.extend_from_slice(cmd);
    }
    Ok(out)
}

/// The plan of the run options and the positional `WHEN` words.
fn plan(opts: &RunOpts, when_words: &[String]) -> Result<Plan, Usage> {
    let positional = when_of(when_words)?;
    let timeout = match &opts.timeout {
        None => None,
        Some(text) => Some(match duration::parse_when(text) {
            Some(when) => when.map_err(out_of_range)?,
            None if text.trim().to_ascii_lowercase().starts_with("until") => {
                return Err(Usage::NotATime(text.trim().to_owned()));
            }
            None => return Err(Usage::NotADuration(text.clone())),
        }),
    };
    if positional.is_some() && timeout.is_some() {
        return Err(Usage::TwoDurations);
    }
    Ok(Plan {
        kinds: Kinds {
            idle: opts.idle,
            display: opts.display,
            disk: opts.disk,
            system: opts.system,
            user: opts.user,
            lid_closed: opts.lid_closed,
        },
        limits: LimitFlags {
            battery_floor: opts.battery_floor,
            no_thermal_limit: opts.no_thermal_limit,
            resume: opts.resume,
            no_resume: opts.no_resume,
        },
        when: positional.or(timeout),
        wait: opts.wait,
        ..Plan::default()
    })
}

/// The positional `WHEN` words as one `WHEN`: they must all be part of it.
fn when_of(words: &[String]) -> Result<Option<When>, Usage> {
    if words.is_empty() {
        return Ok(None);
    }
    match duration::longest_run(words) {
        Some((n, when)) if n == words.len() => when.map(Some).map_err(out_of_range),
        Some(_) => Err(Usage::TwoDurations),
        None if is_until(OsStr::new(&words[0])) => Err(not_a_time(words)),
        None => Err(Usage::NotADuration(words.join(" "))),
    }
}

fn lossy(s: &OsStr) -> String {
    s.to_string_lossy().into_owned()
}

fn out_of_range(e: WhenError) -> Usage {
    match e {
        WhenError::TooShort => Usage::TooShort,
        WhenError::TooLong => Usage::TooLong,
        WhenError::Repeated(unit) => Usage::RepeatedUnit(unit.name()),
    }
}

fn is_until(token: &OsStr) -> bool {
    token.as_bytes().eq_ignore_ascii_case(b"until")
}

/// The not-a-time error: `until` joined with the next token, if there is one.
fn not_a_time<S: AsRef<OsStr>>(tokens: &[S]) -> Usage {
    let text: Vec<String> = tokens.iter().take(2).map(|t| lossy(t.as_ref())).collect();
    Usage::NotATime(text.join(" "))
}

#[cfg(test)]
mod tests;
