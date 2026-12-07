//! `parse_dropin(argv) -> DropInParse`: everything `/usr/bin/caffeinate` accepts (`-dimsu`,
//! `-t`, `-w`, clustering, `--`, the first operand starting the utility) with the same meaning,
//! plus 0.9.0's long names and run options, `-e` and its limits, `-h` and `-V`. Hand-written,
//! like Apple's getopt walk: no `clap`. Pure.
//!
//! Values are stricter than Apple's `strtol(…, 0)`: `-t` takes plain decimal seconds or a
//! duration with units (`10m`, `1h30m`, `"1 hour 30 minutes"`), `-w` a plain decimal pid; hex,
//! octal, signs, spaces and trailing garbage are usage errors instead of silently meaning
//! something else.

use std::ffi::OsString;
use std::os::unix::ffi::{OsStrExt, OsStringExt};

use caffeinate2_core::duration::{self, WhenError};
use caffeinate2_core::settings::{Floor, LidClosedLimits};
use caffeinate2_sys::kind::{self, Kind};

// The bits of `DropInPlan::flags`, one per flag (`-i`, `-d`, `-s`, `-u`, `-m`), in Apple's
// `assertionMap` order (`caffeinate2_sys::kind`).
pub const IDLE: u8 = kind::info(Kind::IdleSystemSleep).dropin_bit;
pub const DISPLAY: u8 = kind::info(Kind::IdleDisplaySleep).dropin_bit;
pub const SYSTEM: u8 = kind::info(Kind::SystemSleep).dropin_bit;
pub const USER: u8 = kind::info(Kind::UserActive).dropin_bit;
pub const DISK: u8 = kind::info(Kind::DiskIdle).dropin_bit;

/// The largest plain `-t` (seconds): the most whose nanoseconds fit the kqueue timer's
/// `int64_t`, about 292 years. Apple's tool wraps larger values into an immediate exit.
pub const MAX_TIMEOUT: u64 = 9_223_372_036;

/// What the drop-in does with its arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DropInParse {
    /// Hold as `plan` says.
    Run(DropInPlan),
    /// Write `stdout` to fd 1 and `stderr` to fd 2, and exit with `code`, before anything else
    /// happens.
    Exit {
        code: i32,
        stdout: Vec<u8>,
        stderr: Vec<u8>,
    },
}

/// The parsed options.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DropInPlan {
    /// [`IDLE`] | [`DISPLAY`] | [`SYSTEM`] | [`USER`] | [`DISK`]: the IOKit assertions. No flag
    /// means idle, unless `-e` was given: `-e` alone holds no assertion.
    pub flags: u8,
    /// Seconds, at most [`MAX_TIMEOUT`]; 0 is no timeout.
    pub timeout: u64,
    /// The pid to wait for; 0 is none.
    pub waitforpid: i32,
    /// `argv[optind..]` when non-empty (with `--shell`, `/bin/sh -c "<them joined>"`); never
    /// `Some` of an empty list.
    pub utility: Option<Vec<OsString>>,
    /// `-e`: Lid-Closed Mode through the helper, with these limits.
    pub lid_closed: Option<LidClosedLimits>,
    /// `--dry-run`: no assertion and no helper hold.
    pub dry_run: bool,
    /// `-v`: say on stderr what is held.
    pub verbose: bool,
    /// `--drop-root`: under sudo, run the utility as the invoking user.
    pub drop_root: bool,
}

/// The help text, on stdout for `-h` / `--help`.
pub const HELP: &str = concat!(
    "caffeinate2 ",
    env!("CARGO_PKG_VERSION"),
    " - keep this Mac awake, like caffeinate

Usage: caffeinate2 [options] [command [argument ...]]

With a command, the Mac stays awake while the command runs. Without one, it
stays awake until -t or -w ends the run, or until caffeinate2 is stopped.

Options:
  -i, --system          prevent idle system sleep (the default)
  -d, --display         prevent display sleep
  -m, --disk            prevent disk idle sleep
  -s, --system-on-ac    prevent system sleep (on AC power only)
  -u, --user-active     declare the user active (for 5 seconds without -t)
  -t, --timeout SECS    stop after SECS seconds, or after a duration such
                        as 10m, 1h30m or \"1 hour 30 minutes\"; 0 is no limit
  -w, --waitfor PID     stop when process PID exits; 0 is no process
  -e, --lid-closed      Lid-Closed Mode: stay awake with the lid closed too
                        (needs the helper: caff helper install)
      --battery-floor PCT|off
                        with -e: stop at this battery charge (default 15)
      --no-thermal-limit
                        with -e: keep going when the Mac gets hot
      --no-resume       with -e: stop at a limit instead of pausing
      --shell           run the command through /bin/sh -c
      --drop-root       under sudo, run the command as the invoking user
      --dry-run         hold nothing; only run the command or wait
  -v, --verbose         say what is held, on stderr
  -h, --help            show this help
  -V, --version         show the version

Lid-Closed Mode uses the default limits and the options above; caffeinate2
does not read config.toml (caff does). Everything caffeinate(8) accepts
works the same. Status, the helper and settings are managed with caff.
"
);

/// `-V` / `--version`, on stdout.
pub const VERSION: &str = concat!("caffeinate2 ", env!("CARGO_PKG_VERSION"), "\n");

/// One option, short or long.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Opt {
    /// An IOKit assertion flag (its bit).
    Kind(u8),
    LidClosed,
    Timeout,
    Wait,
    BatteryFloor,
    NoThermalLimit,
    Resume,
    NoResume,
    Shell,
    DryRun,
    Verbose,
    DropRoot,
    Help,
    Version,
    /// A 0.9.0 action that `caff` now does: its `caff` command line.
    Moved(&'static str),
}

impl Opt {
    const fn takes_value(self) -> bool {
        matches!(self, Opt::Timeout | Opt::Wait | Opt::BatteryFloor)
    }
}

/// The long options, with 0.9.0's names and meanings (`--system` is `-i`, as in 0.9.0).
const LONG: [(&str, Opt); 23] = [
    ("display", Opt::Kind(DISPLAY)),
    ("disk", Opt::Kind(DISK)),
    ("system", Opt::Kind(IDLE)),
    ("system-on-ac", Opt::Kind(SYSTEM)),
    ("user-active", Opt::Kind(USER)),
    ("timeout", Opt::Timeout),
    ("waitfor", Opt::Wait),
    ("lid-closed", Opt::LidClosed),
    ("entirely", Opt::LidClosed),
    ("battery-floor", Opt::BatteryFloor),
    ("no-thermal-limit", Opt::NoThermalLimit),
    ("resume", Opt::Resume),
    ("no-resume", Opt::NoResume),
    ("shell", Opt::Shell),
    ("dry-run", Opt::DryRun),
    ("verbose", Opt::Verbose),
    ("drop-root", Opt::DropRoot),
    ("help", Opt::Help),
    ("version", Opt::Version),
    ("status", Opt::Moved("caff status")),
    ("install-helper", Opt::Moved("caff helper install")),
    ("uninstall-helper", Opt::Moved("caff helper uninstall")),
    ("install-helper-internal", Opt::Moved("caff helper install")),
];

fn short(byte: u8) -> Option<Opt> {
    if let Some(k) = kind::from_flag(byte) {
        return Some(Opt::Kind(kind::info(k).dropin_bit));
    }
    Some(match byte {
        b'e' => Opt::LidClosed,
        b't' => Opt::Timeout,
        b'w' => Opt::Wait,
        b'v' => Opt::Verbose,
        b'h' => Opt::Help,
        b'V' => Opt::Version,
        _ => return None,
    })
}

/// What ends the walk early.
#[derive(Debug)]
enum Stop {
    Help,
    Version,
    /// The 0.9.0 flag as typed, and its `caff` command line.
    Moved(String, &'static str),
    /// A usage error's message.
    Usage(String),
}

/// The options as they are seen.
#[derive(Debug, Default)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "one per on/off option, as typed"
)]
struct Seen {
    flags: u8,
    timeout: u64,
    waitforpid: i32,
    lid_closed: bool,
    battery_floor: Option<Floor>,
    no_thermal_limit: bool,
    resume: bool,
    no_resume: bool,
    shell: bool,
    dry_run: bool,
    verbose: bool,
    drop_root: bool,
    /// The first `-e` limit given, as typed, for the error without `-e`.
    limit_option: Option<String>,
}

impl Seen {
    /// Applies `opt`, typed as `shown`, with its value when it takes one.
    fn apply(&mut self, opt: Opt, shown: &str, value: &[u8]) -> Result<(), Stop> {
        match opt {
            Opt::Kind(bit) => self.flags |= bit,
            Opt::LidClosed => self.lid_closed = true,
            Opt::Timeout => self.timeout = timeout(value).map_err(Stop::Usage)?,
            Opt::Wait => self.waitforpid = pid(value).map_err(Stop::Usage)?,
            Opt::BatteryFloor => self.battery_floor = Some(floor(value).map_err(Stop::Usage)?),
            Opt::NoThermalLimit => self.no_thermal_limit = true,
            Opt::Resume => self.resume = true,
            Opt::NoResume => self.no_resume = true,
            Opt::Shell => self.shell = true,
            Opt::DryRun => self.dry_run = true,
            Opt::Verbose => self.verbose = true,
            Opt::DropRoot => self.drop_root = true,
            Opt::Help => return Err(Stop::Help),
            Opt::Version => return Err(Stop::Version),
            Opt::Moved(caff) => return Err(Stop::Moved(shown.to_owned(), caff)),
        }
        if matches!(
            opt,
            Opt::BatteryFloor | Opt::NoThermalLimit | Opt::Resume | Opt::NoResume
        ) {
            self.limit_option.get_or_insert_with(|| shown.to_owned());
        }
        Ok(())
    }
}

/// Parses `argv` (with `argv[0]`).
#[must_use]
pub fn parse_dropin(argv: &[OsString]) -> DropInParse {
    match walk(argv) {
        Ok(plan) => DropInParse::Run(plan),
        Err(Stop::Help) => exit(0, HELP.as_bytes(), b""),
        Err(Stop::Version) => exit(0, VERSION.as_bytes(), b""),
        Err(Stop::Moved(flag, caff)) => {
            let line = format!("caffeinate2: {flag} is now '{caff}'\n");
            exit(64, b"", line.as_bytes())
        }
        Err(Stop::Usage(message)) => {
            let text = format!("caffeinate2: {message}\nTry 'caffeinate2 --help'.\n");
            exit(1, b"", text.as_bytes())
        }
    }
}

fn exit(code: i32, stdout: &[u8], stderr: &[u8]) -> DropInParse {
    DropInParse::Exit {
        code,
        stdout: stdout.to_vec(),
        stderr: stderr.to_vec(),
    }
}

/// The getopt walk: options until `--`, `-`, or the first word that does not start with `-`;
/// the first stop wins, as in Apple's tool (`-h -x` is help, `-x -h` an error).
fn walk(argv: &[OsString]) -> Result<DropInPlan, Stop> {
    let mut seen = Seen::default();
    let mut at = 1;
    while let Some(token) = argv.get(at) {
        let token = token.as_bytes();
        if token == b"--" {
            at += 1;
            break;
        }
        if token.len() < 2 || token[0] != b'-' {
            break;
        }
        at += 1;
        if let Some(long) = token.strip_prefix(b"--") {
            let (name, inline) = match long.iter().position(|&b| b == b'=') {
                Some(eq) => (&long[..eq], Some(&long[eq + 1..])),
                None => (long, None),
            };
            let shown = format!("--{}", String::from_utf8_lossy(name));
            let Some(&(_, opt)) = LONG.iter().find(|(n, _)| n.as_bytes() == name) else {
                return Err(Stop::Usage(format!("unknown option '{shown}'")));
            };
            let value = match (opt.takes_value(), inline) {
                (true, Some(value)) => value,
                (true, None) => next_value(argv, &mut at, &shown)?,
                (false, Some(_)) => {
                    return Err(Stop::Usage(format!("option '{shown}' takes no value")));
                }
                (false, None) => b"",
            };
            seen.apply(opt, &shown, value)?;
            continue;
        }
        for (i, &byte) in token.iter().enumerate().skip(1) {
            let shown = format!("-{}", byte.escape_ascii());
            let Some(opt) = short(byte) else {
                return Err(Stop::Usage(format!("unknown option '{shown}'")));
            };
            if !opt.takes_value() {
                seen.apply(opt, &shown, b"")?;
                continue;
            }
            // The rest of the cluster, or the next word whatever it is (getopt's rule).
            let value = if i + 1 < token.len() {
                &token[i + 1..]
            } else {
                next_value(argv, &mut at, &shown)?
            };
            seen.apply(opt, &shown, value)?;
            break;
        }
    }
    finish(&seen, argv.get(at..).unwrap_or_default())
}

fn next_value<'a>(argv: &'a [OsString], at: &mut usize, shown: &str) -> Result<&'a [u8], Stop> {
    let value = argv
        .get(*at)
        .ok_or_else(|| Stop::Usage(format!("option '{shown}' needs a value")))?;
    *at += 1;
    Ok(value.as_bytes())
}

/// The plan from what was seen and the operands.
fn finish(seen: &Seen, operands: &[OsString]) -> Result<DropInPlan, Stop> {
    if let Some(option) = &seen.limit_option
        && !seen.lid_closed
    {
        return Err(Stop::Usage(format!(
            "{option} only applies to Lid-Closed Mode (-e)"
        )));
    }
    let lid_closed = seen.lid_closed.then(|| {
        let defaults = LidClosedLimits::default();
        LidClosedLimits {
            battery_floor: seen.battery_floor.unwrap_or(defaults.battery_floor),
            sleep_when_hot: defaults.sleep_when_hot && !seen.no_thermal_limit,
            resume: (defaults.resume || seen.resume) && !seen.no_resume,
        }
    });
    let utility = (!operands.is_empty()).then(|| {
        if seen.shell {
            // 0.9.0: the words joined by spaces, as one `sh -c` script.
            let script = operands
                .iter()
                .map(|w| w.as_bytes())
                .collect::<Vec<_>>()
                .join(&b' ');
            vec![
                OsString::from("/bin/sh"),
                OsString::from("-c"),
                OsString::from_vec(script),
            ]
        } else {
            operands.to_vec()
        }
    });
    let flags = if seen.flags == 0 && !seen.lid_closed {
        IDLE
    } else {
        seen.flags
    };
    Ok(DropInPlan {
        flags,
        timeout: seen.timeout,
        waitforpid: seen.waitforpid,
        utility,
        lid_closed,
        dry_run: seen.dry_run,
        verbose: seen.verbose,
        drop_root: seen.drop_root,
    })
}

/// A run of ASCII digits with no leading zero (but `0` itself): the only number form taken.
fn decimal(value: &[u8]) -> Option<&str> {
    let plain = !value.is_empty()
        && value.iter().all(u8::is_ascii_digit)
        && (value.len() == 1 || value[0] != b'0');
    plain.then(|| std::str::from_utf8(value).unwrap_or_default())
}

/// `-t`: plain decimal seconds (0 is no timeout), or a duration with units.
fn timeout(value: &[u8]) -> Result<u64, String> {
    let shown = String::from_utf8_lossy(value);
    if let Some(digits) = decimal(value) {
        return digits
            .parse::<u64>()
            .ok()
            .filter(|&secs| secs <= MAX_TIMEOUT)
            .ok_or_else(|| format!("the timeout '{shown}' is too long"));
    }
    if value.len() > 1 && value.iter().all(u8::is_ascii_digit) {
        return Err(format!(
            "'{shown}' has a leading zero, which caffeinate reads as octal; write the seconds \
             in decimal"
        ));
    }
    let parsed = std::str::from_utf8(value)
        .ok()
        .and_then(duration::parse_parts);
    match parsed {
        Some(Ok(secs)) => Ok(secs),
        Some(Err(WhenError::TooShort)) => Err(format!(
            "the timeout '{shown}' is under 1 second (0 is no timeout)"
        )),
        Some(Err(WhenError::TooLong)) => Err(format!(
            "the timeout '{shown}' is too long (the limit for a duration is 365 days)"
        )),
        Some(Err(WhenError::Repeated(unit))) => Err(format!(
            "the timeout '{shown}' gives {} twice (write 1h30m, not 1h 1h)",
            unit.name()
        )),
        None => Err(format!(
            "'{shown}' is not a timeout: give seconds (90) or a duration (10m, 1h30m)"
        )),
    }
}

/// `-w`: a plain decimal pid; 0 is none.
fn pid(value: &[u8]) -> Result<i32, String> {
    decimal(value)
        .and_then(|digits| digits.parse::<i32>().ok())
        .ok_or_else(|| format!("'{}' is not a process ID", String::from_utf8_lossy(value)))
}

/// `--battery-floor`: 1 to 100, or `off`.
fn floor(value: &[u8]) -> Result<Floor, String> {
    if value == b"off" {
        return Ok(Floor::Off);
    }
    decimal(value)
        .and_then(|digits| digits.parse::<u8>().ok())
        .filter(|p| (1..=100).contains(p))
        .map(Floor::Percent)
        .ok_or_else(|| {
            format!(
                "'{}' is not a battery floor: give a percentage from 1 to 100, or off",
                String::from_utf8_lossy(value)
            )
        })
}

#[cfg(test)]
mod tests {
    use std::os::unix::ffi::OsStringExt;

    use super::*;

    fn line(args: &[&[u8]]) -> Vec<OsString> {
        let mut line = vec![OsString::from("caffeinate2")];
        line.extend(args.iter().map(|arg| OsString::from_vec(arg.to_vec())));
        line
    }

    fn run(args: &[&[u8]]) -> DropInPlan {
        match parse_dropin(&line(args)) {
            DropInParse::Run(plan) => plan,
            other @ DropInParse::Exit { .. } => panic!("{args:?}: expected a plan, got {other:?}"),
        }
    }

    /// The usage error of `args`: exit 1, nothing on stdout, the message and the hint.
    fn usage(args: &[&[u8]], message: &str) {
        assert_eq!(
            parse_dropin(&line(args)),
            DropInParse::Exit {
                code: 1,
                stdout: Vec::new(),
                stderr: format!("caffeinate2: {message}\nTry 'caffeinate2 --help'.\n").into(),
            },
            "{args:?}"
        );
    }

    fn plan(flags: u8, timeout: u64, waitforpid: i32, utility: Option<&[&[u8]]>) -> DropInPlan {
        DropInPlan {
            flags,
            timeout,
            waitforpid,
            utility: utility.map(|args| {
                args.iter()
                    .map(|arg| OsString::from_vec(arg.to_vec()))
                    .collect()
            }),
            lid_closed: None,
            dry_run: false,
            verbose: false,
            drop_root: false,
        }
    }

    // ---------- What Apple's tool accepts, with its meaning ----------

    #[test]
    fn no_arguments_is_idle_forever() {
        assert_eq!(run(&[]), plan(IDLE, 0, 0, None));
    }

    #[test]
    fn each_flag_alone_has_no_implicit_idle() {
        assert_eq!(run(&[b"-d"]), plan(DISPLAY, 0, 0, None));
        assert_eq!(run(&[b"-m"]), plan(DISK, 0, 0, None));
        assert_eq!(run(&[b"-s"]), plan(SYSTEM, 0, 0, None));
        assert_eq!(run(&[b"-u"]), plan(USER, 0, 0, None));
        assert_eq!(run(&[b"-i"]), plan(IDLE, 0, 0, None));
    }

    #[test]
    fn clusters_and_repeats() {
        assert_eq!(
            run(&[b"-dims"]),
            plan(IDLE | DISPLAY | SYSTEM | DISK, 0, 0, None)
        );
        assert_eq!(run(&[b"-d", b"-d"]), plan(DISPLAY, 0, 0, None));
        assert_eq!(
            run(&[b"-dimsu"]),
            plan(IDLE | DISPLAY | SYSTEM | USER | DISK, 0, 0, None)
        );
    }

    #[test]
    fn timeout_forms() {
        assert_eq!(run(&[b"-t", b"5"]), plan(IDLE, 5, 0, None));
        assert_eq!(run(&[b"-t5"]), plan(IDLE, 5, 0, None));
        assert_eq!(run(&[b"-dt5"]), plan(DISPLAY, 5, 0, None));
        assert_eq!(run(&[b"-t", b"5", b"-t", b"0"]), plan(IDLE, 0, 0, None));
    }

    #[test]
    fn t0_and_w0_mean_none() {
        assert_eq!(run(&[b"-t", b"0"]), plan(IDLE, 0, 0, None));
        assert_eq!(run(&[b"-w", b"0"]), plan(IDLE, 0, 0, None));
    }

    #[test]
    fn wait_forms() {
        assert_eq!(run(&[b"-w", b"123"]), plan(IDLE, 0, 123, None));
        assert_eq!(run(&[b"-w123"]), plan(IDLE, 0, 123, None));
        assert_eq!(run(&[b"-w", b"2147483647"]), plan(IDLE, 0, i32::MAX, None));
    }

    #[test]
    fn double_dash_ends_options() {
        assert_eq!(run(&[b"--"]), plan(IDLE, 0, 0, None));
        assert_eq!(run(&[b"-t", b"5", b"--"]), plan(IDLE, 5, 0, None));
        assert_eq!(run(&[b"--", b"-x"]), plan(IDLE, 0, 0, Some(&[b"-x"])));
        assert_eq!(
            run(&[b"--", b"--", b"x"]),
            plan(IDLE, 0, 0, Some(&[b"--", b"x"]))
        );
    }

    #[test]
    fn the_first_operand_starts_the_utility() {
        assert_eq!(run(&[b"-"]), plan(IDLE, 0, 0, Some(&[b"-"])));
        assert_eq!(
            run(&[b"make", b"-d"]),
            plan(IDLE, 0, 0, Some(&[b"make", b"-d"]))
        );
        assert_eq!(
            run(&[b"-w", b"5", b"make"]),
            plan(IDLE, 0, 5, Some(&[b"make"]))
        );
        assert_eq!(run(&[b""]), plan(IDLE, 0, 0, Some(&[b""])));
        assert_eq!(
            run(&[b"printf", b"\xff"]),
            plan(IDLE, 0, 0, Some(&[b"printf", b"\xff"]))
        );
        // A word is a utility, never a subcommand.
        assert_eq!(run(&[b"status"]), plan(IDLE, 0, 0, Some(&[b"status"])));
    }

    #[test]
    fn missing_values() {
        usage(&[b"-t"], "option '-t' needs a value");
        usage(&[b"-dt"], "option '-t' needs a value");
        usage(&[b"-w"], "option '-w' needs a value");
        usage(&[b"--timeout"], "option '--timeout' needs a value");
    }

    #[test]
    fn the_next_word_is_the_value_whatever_it_is() {
        usage(
            &[b"-t", b"-d"],
            "'-d' is not a timeout: give seconds (90) or a duration (10m, 1h30m)",
        );
        usage(
            &[b"-t", b"--"],
            "'--' is not a timeout: give seconds (90) or a duration (10m, 1h30m)",
        );
    }

    #[test]
    fn the_first_stop_wins() {
        for args in [&[&b"-h"[..]][..], &[b"-dh"], &[b"-h", b"-x"], &[b"-ht5"]] {
            assert_eq!(
                parse_dropin(&line(args)),
                DropInParse::Exit {
                    code: 0,
                    stdout: HELP.into(),
                    stderr: Vec::new()
                },
                "{args:?}"
            );
        }
        usage(&[b"-x", b"-h"], "unknown option '-x'");
        usage(
            &[b"-t", b"abc", b"-x"],
            "'abc' is not a timeout: give seconds (90) or a duration (10m, 1h30m)",
        );
    }

    // ---------- Apple's strtol quirks, dropped ----------

    #[test]
    fn octal_hex_signs_spaces_and_garbage_are_errors() {
        let not = |v: &str| {
            format!("'{v}' is not a timeout: give seconds (90) or a duration (10m, 1h30m)")
        };
        for v in [
            "0x10", "0X1f", "0b101", "0x", "1.5", "1abc", "1e3", " 5", "+5", "-1", "abc", "", "  ",
            "-", "5d0",
        ] {
            usage(&[b"-t", v.as_bytes()], &not(v));
        }
        let octal = |v: &str| {
            format!(
                "'{v}' has a leading zero, which caffeinate reads as octal; write the seconds in decimal"
            )
        };
        for v in ["010", "08", "00", "02"] {
            usage(&[b"-t", v.as_bytes()], &octal(v));
        }
        usage(&[b"-td"], &not("d"));
        // Apple reads `-t5d` as 5 s (strtol stops at `d`); here `5d` is the duration.
        assert_eq!(run(&[b"-t5d"]), plan(IDLE, 5 * 86_400, 0, None));
    }

    #[test]
    fn out_of_range_timeouts_are_errors() {
        assert_eq!(
            run(&[b"-t", b"9223372036"]),
            plan(IDLE, MAX_TIMEOUT, 0, None)
        );
        usage(
            &[b"-t", b"9223372037"],
            "the timeout '9223372037' is too long",
        );
        usage(
            &[b"-t", b"99999999999999999999"],
            "the timeout '99999999999999999999' is too long",
        );
        // Apple's sticky errno no longer turns a later valid `-t 0` into an error.
        usage(
            &[b"-t", b"99999999999999999999", b"-t", b"0"],
            "the timeout '99999999999999999999' is too long",
        );
    }

    #[test]
    fn bad_pids_are_errors() {
        for v in [
            "-1",
            "abc",
            "4294967297",
            "99999999999999999999",
            "0x10",
            "010",
            " 1",
            "+1",
            "",
        ] {
            usage(
                &[b"-w", v.as_bytes()],
                &format!("'{v}' is not a process ID"),
            );
        }
    }

    #[test]
    fn unknown_options() {
        usage(&[b"-x"], "unknown option '-x'");
        usage(&[b"-:"], "unknown option '-:'");
        usage(&["-dé".as_bytes()], "unknown option '-\\xc3'");
        usage(&[b"--foo"], "unknown option '--foo'");
        usage(&[b"--foo=1"], "unknown option '--foo'");
        usage(&[b"---"], "unknown option '---'");
        usage(&[b"--idle"], "unknown option '--idle'");
    }

    // ---------- Extras ----------

    #[test]
    fn unit_durations_are_0_9_0_s() {
        assert_eq!(run(&[b"-t", b"10m"]), plan(IDLE, 600, 0, None));
        assert_eq!(run(&[b"-t", b"1h30m"]), plan(IDLE, 5400, 0, None));
        assert_eq!(
            run(&[b"-t", b"1 hour 30 minutes"]),
            plan(IDLE, 5400, 0, None)
        );
        assert_eq!(run(&[b"-t", b"1.5h"]), plan(IDLE, 5400, 0, None));
        assert_eq!(run(&[b"-t45s"]), plan(IDLE, 45, 0, None));
        assert_eq!(run(&[b"--timeout=2h"]), plan(IDLE, 7200, 0, None));
        usage(
            &[b"-t", b"0s"],
            "the timeout '0s' is under 1 second (0 is no timeout)",
        );
        usage(
            &[b"-t", b"400d"],
            "the timeout '400d' is too long (the limit for a duration is 365 days)",
        );
        usage(
            &[b"-t", b"1h 1h"],
            "the timeout '1h 1h' gives hours twice (write 1h30m, not 1h 1h)",
        );
        // Clock times are caff's: 0.9.0 did not take them either.
        usage(
            &[b"-t", b"until 5pm"],
            "'until 5pm' is not a timeout: give seconds (90) or a duration (10m, 1h30m)",
        );
    }

    #[test]
    fn help_and_version() {
        for args in [&[&b"-h"[..]][..], &[b"--help"], &[b"-dh"]] {
            assert_eq!(
                parse_dropin(&line(args)),
                exit(0, HELP.as_bytes(), b""),
                "{args:?}"
            );
        }
        for args in [&[&b"-V"[..]][..], &[b"--version"], &[b"-dV"]] {
            assert_eq!(
                parse_dropin(&line(args)),
                exit(0, b"caffeinate2 1.0.0\n", b""),
                "{args:?}"
            );
        }
        assert!(HELP.starts_with("caffeinate2 1.0.0 - "));
        assert!(HELP.lines().all(|l| l.len() <= 76), "help fits 80 columns");
        usage(&[b"--help=x"], "option '--help' takes no value");
    }

    #[test]
    fn long_names_have_0_9_0_meanings() {
        assert_eq!(run(&[b"--display"]), plan(DISPLAY, 0, 0, None));
        assert_eq!(run(&[b"--disk"]), plan(DISK, 0, 0, None));
        assert_eq!(run(&[b"--system"]), plan(IDLE, 0, 0, None), "-i in 0.9.0");
        assert_eq!(run(&[b"--system-on-ac"]), plan(SYSTEM, 0, 0, None));
        assert_eq!(run(&[b"--user-active"]), plan(USER, 0, 0, None));
        assert_eq!(run(&[b"--timeout", b"10"]), plan(IDLE, 10, 0, None));
        assert_eq!(run(&[b"--timeout=10"]), plan(IDLE, 10, 0, None));
        assert_eq!(run(&[b"--waitfor", b"42"]), plan(IDLE, 0, 42, None));
        assert_eq!(run(&[b"--waitfor=42"]), plan(IDLE, 0, 42, None));
        usage(&[b"--display=1"], "option '--display' takes no value");
        usage(&[b"--waitfor="], "'' is not a process ID");
    }

    #[test]
    fn run_options() {
        let p = run(&[b"-v", b"--dry-run", b"--drop-root", b"make"]);
        assert!(p.verbose && p.dry_run && p.drop_root);
        assert_eq!(p.utility, Some(vec![OsString::from("make")]));
        assert!(run(&[b"--verbose"]).verbose);
        assert!(run(&[b"-dv"]).verbose);
        // --shell without a command, like --drop-root, changes nothing (0.9.0).
        assert_eq!(run(&[b"--shell"]), plan(IDLE, 0, 0, None));
    }

    #[test]
    fn shell_joins_the_words_into_one_script() {
        assert_eq!(
            run(&[b"--shell", b"echo", b"a b", b"&&", b"true"]).utility,
            Some(vec![
                OsString::from("/bin/sh"),
                OsString::from("-c"),
                OsString::from("echo a b && true"),
            ])
        );
    }

    #[test]
    fn lid_closed_alone_takes_no_assertion() {
        for args in [&[&b"-e"[..]][..], &[b"--lid-closed"], &[b"--entirely"]] {
            let p = run(args);
            assert_eq!(p.flags, 0, "{args:?}");
            assert_eq!(p.lid_closed, Some(LidClosedLimits::default()), "{args:?}");
        }
        let p = run(&[b"-de", b"-t", b"10m"]);
        assert_eq!((p.flags, p.timeout), (DISPLAY, 600));
        assert!(p.lid_closed.is_some());
        let p = run(&[b"-ei"]);
        assert_eq!(p.flags, IDLE);
    }

    #[test]
    fn lid_closed_limits() {
        let p = run(&[
            b"--battery-floor",
            b"30",
            b"--no-thermal-limit",
            b"--resume",
            b"-e",
        ]);
        assert_eq!(
            p.lid_closed,
            Some(LidClosedLimits {
                battery_floor: Floor::Percent(30),
                sleep_when_hot: false,
                resume: true,
            })
        );
        let off = run(&[b"-e", b"--battery-floor=off"]).lid_closed.unwrap();
        assert_eq!(off.battery_floor, Floor::Off);
        for v in ["0", "101", "15%", "-1", "015", "on"] {
            usage(
                &[b"-e", b"--battery-floor", v.as_bytes()],
                &format!("'{v}' is not a battery floor: give a percentage from 1 to 100, or off"),
            );
        }
        usage(
            &[b"--resume"],
            "--resume only applies to Lid-Closed Mode (-e)",
        );
        usage(
            &[b"--battery-floor", b"20", b"--no-thermal-limit"],
            "--battery-floor only applies to Lid-Closed Mode (-e)",
        );
    }

    #[test]
    fn the_0_9_0_actions_point_at_caff() {
        let rows = [
            ("--status", "caff status"),
            ("--install-helper", "caff helper install"),
            ("--uninstall-helper", "caff helper uninstall"),
            ("--install-helper-internal", "caff helper install"),
        ];
        for (flag, caff) in rows {
            for args in [&[flag.as_bytes()][..], &[b"-d", flag.as_bytes(), b"-x"]] {
                assert_eq!(
                    parse_dropin(&line(args)),
                    exit(
                        64,
                        b"",
                        format!("caffeinate2: {flag} is now '{caff}'\n").as_bytes()
                    ),
                    "{args:?}"
                );
            }
        }
        // An error before it still wins.
        usage(&[b"-x", b"--status"], "unknown option '-x'");
    }
}
