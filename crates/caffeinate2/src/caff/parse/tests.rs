use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;
use std::path::PathBuf;

use clap::error::ErrorKind;

use super::{Action, Kinds, LimitFlags, Parsed, Plan, Usage, parse_caff, subcommand_at};
use crate::caff::cli::{ConfigAction, HelperAction, MenuBarAction};
use caffeinate2_core::duration::{Clock, When};
use caffeinate2_core::settings::{Floor, LidClosedLimits};
use caffeinate2_sys::kind::Kind;

fn parse(args: &[&str]) -> Result<Parsed, clap::Error> {
    let mut full = vec![OsString::from("caff")];
    full.extend(args.iter().map(OsString::from));
    parse_caff(&full)
}

fn run(args: &[&str]) -> Plan {
    match parse(args) {
        Ok(Parsed {
            action: Action::Run(plan),
            ..
        }) => plan,
        other => panic!("{args:?}: {other:?}"),
    }
}

/// The error's kind and its message (the first line, after `error: `).
fn error(args: &[&str]) -> (ErrorKind, String) {
    match parse(args) {
        Err(e) => {
            let text = e.render().to_string();
            let first = text.lines().next().unwrap_or_default();
            (e.kind(), first.trim_start_matches("error: ").to_owned())
        }
        Ok(p) => panic!("{args:?}: {p:?}"),
    }
}

fn usage(args: &[&str]) -> String {
    let (kind, text) = error(args);
    assert_eq!(kind, ErrorKind::ValueValidation, "{args:?}: {text}");
    text
}

fn secs(args: &[&str]) -> (Option<When>, Option<Vec<String>>) {
    let plan = run(args);
    let cmd = plan.command.map(|c| {
        c.into_iter()
            .map(|a| a.into_string().unwrap())
            .collect::<Vec<_>>()
    });
    (plan.when, cmd)
}

#[expect(clippy::unnecessary_wraps, reason = "compared with `Option` fields")]
fn cmd(words: &[&str]) -> Option<Vec<String>> {
    Some(words.iter().map(|w| (*w).to_owned()).collect())
}

#[expect(clippy::unnecessary_wraps, reason = "compared with `Option` fields")]
const fn d(s: u64) -> Option<When> {
    Some(When::Duration(s))
}

#[expect(clippy::unnecessary_wraps, reason = "compared with `Option` fields")]
const fn until(hour: u8, minute: u8) -> Option<When> {
    Some(When::Deadline(Clock { hour, minute }))
}

#[test]
fn durations() {
    assert_eq!(secs(&["90"]), (d(90), None));
    for a in [
        &["10m"][..],
        &["10", "m"],
        &["10", "min"],
        &["10", "minutes"],
    ] {
        assert_eq!(secs(a), (d(600), None), "{a:?}");
    }
    for a in [
        &["1h30m"][..],
        &["1h", "30m"],
        &["1", "hour", "30", "minutes"],
        &["1 hour and 30 minutes"],
        &["1h,", "30m"],
    ] {
        assert_eq!(secs(a), (d(5400), None), "{a:?}");
    }
    assert_eq!(secs(&["1.5h"]), (d(5400), None));
    assert_eq!(secs(&["0.5d"]), (d(43_200), None));
    assert_eq!(secs(&["1.5s"]), (d(2), None));
    assert_eq!(secs(&["0.5s"]), (d(1), None));
    assert_eq!(usage(&["0.4s"]), Usage::TooShort.text());
    assert_eq!(usage(&["0"]), Usage::TooShort.text());
    assert_eq!(usage(&["366d"]), Usage::TooLong.text());
}

#[test]
fn duration_then_command() {
    assert_eq!(
        secs(&["1", "hour", "30", "minutes", "make", "-j8"]),
        (d(5400), cmd(&["make", "-j8"]))
    );
    assert_eq!(secs(&["5", "make"]), (d(5), cmd(&["make"])));
    assert_eq!(secs(&["10", "m4", "build"]), (d(10), cmd(&["m4", "build"])));
    assert_eq!(
        secs(&["7z", "a", "x.7z", "dir"]),
        (None, cmd(&["7z", "a", "x.7z", "dir"]))
    );
    assert_eq!(secs(&["1hr30", "make"]), (None, cmd(&["1hr30", "make"])));
    assert_eq!(secs(&["2h", "--", "5s"]), (d(7200), cmd(&["5s"])));
    assert_eq!(secs(&["--", "2h"]), (None, cmd(&["2h"])));
}

// `-t` takes one value; a word after it that would lengthen the duration is an error, not
// silently the duration (`caff -t 5 s` used to be five seconds and no command).
#[test]
fn timeout_takes_one_value() {
    assert_eq!(secs(&["-t", "90"]), (d(90), None));
    assert_eq!(secs(&["-t90"]), (d(90), None));
    assert_eq!(secs(&["--timeout=90"]), (d(90), None));
    assert_eq!(
        secs(&["--timeout", "2h", "make"]),
        (d(7200), cmd(&["make"]))
    );
    assert_eq!(
        secs(&["-t", "1 hour 30 minutes", "make"]),
        (d(5400), cmd(&["make"]))
    );
    assert_eq!(secs(&["-t", "until 17:30"]), (until(17, 30), None));
    assert_eq!(secs(&["-t", "5", "--", "s"]), (d(5), cmd(&["s"])));
    for args in [
        &["-t", "5", "s"][..],
        &["-t5", "s"],
        &["--timeout=1", "hour"],
        &["-t", "2h", "30m"],
        &["-dt", "1", "hour", "make"],
    ] {
        let text = usage(args);
        assert!(text.starts_with("-t takes one value"), "{args:?}: {text}");
    }
    assert_eq!(
        Usage::TimeoutTakesOne {
            value: "5".into(),
            next: "s".into()
        }
        .text(),
        "-t takes one value, so 's' after '-t 5' is ambiguous: quote a longer duration \
         (-t '5 s') or put -- before the command (-t 5 -- s)"
    );
}

#[test]
fn bad_durations_and_times() {
    assert_eq!(
        usage(&["-t", "abc"]),
        Usage::NotADuration("abc".into()).text()
    );
    assert_eq!(usage(&["-t", "0"]), Usage::TooShort.text());
    assert_eq!(
        usage(&["--timeout="]),
        Usage::NotADuration(String::new()).text()
    );
    for (args, text) in [
        (&["until", "25:00"][..], "until 25:00"),
        (&["until", "5"], "until 5"),
        (&["until"], "until"),
        (&["-t", "until 24:00"], "until 24:00"),
    ] {
        assert_eq!(usage(args), Usage::NotATime(text.into()).text(), "{args:?}");
    }
    assert_eq!(
        secs(&["--", "until", "17:30"]),
        (None, cmd(&["until", "17:30"]))
    );
}

// Duplicate durations say so, whatever the form.
#[test]
fn a_duration_given_twice() {
    for args in [&["1h1h"][..], &["1h", "1h", "make"], &["2h", "1h"]] {
        assert_eq!(usage(args), Usage::RepeatedUnit("hours").text(), "{args:?}");
    }
    for args in [
        &["2h", "-t", "1h"][..],
        &["-t", "1h", "-d", "2h"],
        &["-t", "1h", "5", "make"],
    ] {
        assert_eq!(usage(args), Usage::TwoDurations.text(), "{args:?}");
    }
    let (kind, _) = error(&["-t", "1h", "-t", "2h"]);
    assert_eq!(kind, ErrorKind::ArgumentConflict);
    let (kind, _) = error(&["-w", "1", "-w", "2"]);
    assert_eq!(kind, ErrorKind::ArgumentConflict);
}

#[test]
fn until_times() {
    assert_eq!(secs(&["until", "17:30"]), (until(17, 30), None));
    assert_eq!(secs(&["UNTIL", "0:00"]), (until(0, 0), None));
    assert_eq!(
        secs(&["until", "17:30", "make"]),
        (until(17, 30), cmd(&["make"]))
    );
    assert_eq!(secs(&["until", "5:30", "pm"]), (until(17, 30), None));
    assert_eq!(secs(&["5:30pm", "make"]), (until(17, 30), cmd(&["make"])));
    assert_eq!(secs(&["1w"]), (d(604_800), None));
}

#[test]
fn subcommands_only_as_the_first_word() {
    let action = |args: &[&str]| parse(args).unwrap().action;
    assert!(matches!(action(&["status"]), Action::Status(_)));
    assert!(matches!(action(&["-q", "status", "-vj"]), Action::Status(a) if a.verbose && a.json));
    assert!(matches!(
        action(&["helper", "install"]),
        Action::Helper(HelperAction::Install)
    ));
    assert!(matches!(
        action(&["menu-bar", "restart"]),
        Action::MenuBar(MenuBarAction::Restart)
    ));
    assert!(matches!(
        action(&["--config", "/x.toml", "config", "get", "lid_closed.resume"]),
        Action::Config(ConfigAction::Get { key }) if key == "lid_closed.resume"
    ));
    assert_eq!(secs(&["-e", "status"]), (None, cmd(&["status"])));
    assert_eq!(secs(&["--", "status"]), (None, cmd(&["status"])));
    assert_eq!(secs(&["2h", "helper"]), (d(7200), cmd(&["helper"])));
    assert_eq!(secs(&["Status"]), (None, cmd(&["Status"])));
    let (kind, _) = error(&["status", "--bogus"]);
    assert_eq!(kind, ErrorKind::UnknownArgument);
    let (kind, _) = error(&["helper"]);
    assert_eq!(kind, ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand);
}

// `--log-level` is global and long-only (`caff status -v` keeps its `-v`): before a subcommand,
// after it, or before a run; a bad level is a usage error.
#[test]
fn instance_dir_is_global() {
    let dir = |args: &[&str]| parse(args).unwrap().global.instance_dir;
    assert_eq!(
        dir(&["--instance-dir", "/tmp/d", "status", "-v"]),
        Some(PathBuf::from("/tmp/d"))
    );
    assert_eq!(
        dir(&["status", "--instance-dir=/tmp/e"]),
        Some(PathBuf::from("/tmp/e"))
    );
    assert_eq!(dir(&["status"]), None);
    let words: Vec<OsString> = ["--instance-dir", "/tmp/d", "start", "1h"]
        .iter()
        .map(OsString::from)
        .collect();
    assert_eq!(
        subcommand_at(&words),
        Some(2),
        "start keeps the option for its session"
    );
}

#[test]
fn log_level_is_global() {
    use tracing_subscriber::filter::LevelFilter;
    let level = |args: &[&str]| parse(args).unwrap().global.log_level;
    assert_eq!(
        level(&["--log-level", "debug", "status"]),
        Some(LevelFilter::DEBUG)
    );
    assert_eq!(
        level(&["--log-level=TRACE", "status", "-v"]),
        Some(LevelFilter::TRACE)
    );
    assert_eq!(
        level(&["status", "--log-level", "info"]),
        Some(LevelFilter::INFO)
    );
    assert_eq!(
        level(&["--log-level", "off", "10m"]),
        Some(LevelFilter::OFF)
    );
    assert_eq!(level(&["status"]), None);
    assert!(matches!(
        parse(&["--log-level", "debug", "status", "-v"]).unwrap().action,
        Action::Status(a) if a.verbose
    ));
    let (kind, _) = error(&["--log-level", "loud", "status"]);
    assert_eq!(kind, ErrorKind::ValueValidation);
}

#[test]
fn every_option_short_and_long() {
    type Get = fn(&Kinds) -> bool;
    let pairs: [(&str, &str, Get); 6] = [
        ("-i", "--idle", |k| k.idle),
        ("-d", "--display", |k| k.display),
        ("-m", "--disk", |k| k.disk),
        ("-s", "--system", |k| k.system),
        ("-u", "--user-active", |k| k.user),
        ("-e", "--lid-closed", |k| k.lid_closed),
    ];
    for (short, long, get) in pairs {
        for opt in [short, long] {
            let k = run(&[opt]).kinds;
            assert!(get(&k), "{opt}");
        }
    }
    assert!(run(&["--entirely"]).kinds.lid_closed);
    assert_eq!(run(&["-w", "42"]).wait, Some(42));
    assert_eq!(run(&["-w42"]).wait, Some(42));
    assert_eq!(run(&["--wait=42"]).wait, Some(42));
    assert!(run(&["-q"]).quiet);
    assert!(matches!(error(&["-h"]).0, ErrorKind::DisplayHelp));
    assert!(matches!(error(&["--version"]).0, ErrorKind::DisplayVersion));
}

#[test]
fn limits_for_one_run() {
    let p = run(&[
        "-e",
        "--battery-floor",
        "20",
        "--no-thermal-limit",
        "--resume",
    ]);
    assert_eq!(
        p.limits,
        LimitFlags {
            battery_floor: Some(Floor::Percent(20)),
            no_thermal_limit: true,
            resume: true,
            no_resume: false,
        }
    );
    assert_eq!(
        p.limits.apply(LidClosedLimits::default()),
        LidClosedLimits {
            battery_floor: Floor::Percent(20),
            sleep_when_hot: false,
            resume: true
        }
    );
    assert_eq!(
        run(&["-e", "--battery-floor=off"]).limits.battery_floor,
        Some(Floor::Off)
    );
    assert_eq!(
        LimitFlags::default().apply(LidClosedLimits::default()),
        LidClosedLimits::default()
    );
    let (kind, text) = error(&["-e", "--battery-floor", "0"]);
    assert_eq!(kind, ErrorKind::ValueValidation);
    assert!(text.contains("1 to 100, or off"), "{text}");
    // The limits are Lid-Closed Mode's: without -e they are a mistake.
    let (kind, _) = error(&["--resume"]);
    assert_eq!(kind, ErrorKind::MissingRequiredArgument);
}

#[test]
fn clusters_and_attached_values() {
    let k = run(&["-de"]).kinds;
    assert!(k.display && k.lid_closed && !k.idle);
    let p = run(&["-dt1h"]);
    assert!(p.kinds.display);
    assert_eq!(p.when, d(3600));
    let p = run(&["-dw123"]);
    assert_eq!((p.kinds.display, p.wait), (true, Some(123)));
    assert_eq!(run(&["-dw", "123"]).wait, Some(123));
    assert!(matches!(error(&["-dh"]).0, ErrorKind::DisplayHelp));
}

#[test]
fn options_before_and_after_when() {
    let p = run(&["-d", "2h", "-e", "make", "-d"]);
    assert!(p.kinds.display && p.kinds.lid_closed);
    assert_eq!(p.when, d(7200));
    assert_eq!(p.command, Some(vec!["make".into(), "-d".into()]));
    assert!(matches!(error(&["2h", "-h"]).0, ErrorKind::DisplayHelp));
    assert_eq!(secs(&["make", "-h"]), (None, cmd(&["make", "-h"])));
}

#[test]
fn default_kinds() {
    assert_eq!(run(&[]).kinds.iokit(), [Kind::IdleSystemSleep]);
    assert_eq!(run(&["-e"]).kinds.iokit(), []);
    assert_eq!(run(&["-e", "-d"]).kinds.iokit(), [Kind::IdleDisplaySleep]);
    assert_eq!(
        run(&["-idmsu"]).kinds.iokit(),
        [
            Kind::IdleSystemSleep,
            Kind::IdleDisplaySleep,
            Kind::DiskIdle,
            Kind::SystemSleep,
            Kind::UserActive
        ]
    );
}

#[test]
fn nothing_is_mode_n_until_stopped() {
    assert_eq!(run(&[]), Plan::default());
    assert_eq!(run(&["--"]), Plan::default());
}

// Unknown options and values a flag does not take are clap's errors, naming the argument.
#[test]
fn unknown_options_and_stray_values() {
    let (kind, text) = error(&["-x"]);
    assert_eq!(kind, ErrorKind::UnknownArgument);
    assert!(text.contains("'-x'"), "{text}");
    let (kind, text) = error(&["--idle=1"]);
    assert_eq!(kind, ErrorKind::TooManyValues);
    assert!(text.contains("'1'") && text.contains("--idle"), "{text}");
    assert_eq!(error(&["--Idle"]).0, ErrorKind::UnknownArgument);
    assert_eq!(error(&["-t"]).0, ErrorKind::InvalidValue);
    assert_eq!(error(&["-w"]).0, ErrorKind::InvalidValue);
    let argv = vec![
        OsString::from("caff"),
        OsString::from_vec(b"-\xff".to_vec()),
    ];
    assert!(parse_caff(&argv).is_err());
}

#[test]
fn bad_pids() {
    for bad in ["abc", "0", "+5", "12x", "99999999999"] {
        let (kind, text) = error(&["-w", bad]);
        assert_eq!(kind, ErrorKind::ValueValidation, "{bad}");
        assert!(text.contains("not a process ID"), "{bad}: {text}");
    }
}

#[test]
fn wait_with_a_command() {
    assert_eq!(usage(&["-w", "1", "make"]), Usage::WaitWithCommand.text());
    assert_eq!(
        usage(&["-w", "1", "--", "make"]),
        Usage::WaitWithCommand.text()
    );
    assert_eq!(run(&["-w", "1", "--"]).wait, Some(1));
}

#[test]
fn command_arguments_pass_byte_exact() {
    let argv = vec![
        OsString::from("caff"),
        OsString::from("2h"),
        OsString::from("x"),
        OsString::from_vec(b"\xff-".to_vec()),
    ];
    let Ok(Parsed {
        action: Action::Run(plan),
        ..
    }) = parse_caff(&argv)
    else {
        panic!()
    };
    assert_eq!(
        plan.command.unwrap()[1],
        OsString::from_vec(b"\xff-".to_vec())
    );
    assert_eq!(secs(&["-"]), (None, cmd(&["-"])));
}

#[test]
fn shell_scripts() {
    let p = run(&["-c", "make", "&&", "make install"]);
    assert!(p.shell);
    assert_eq!(
        p.argv().unwrap(),
        ["/bin/sh", "-c", "make && make install"].map(OsString::from)
    );
    assert_eq!(run(&["make"]).argv().unwrap(), [OsString::from("make")]);
    assert_eq!(error(&["-c"]).0, ErrorKind::MissingRequiredArgument);
}

#[test]
fn start_takes_options_and_when() {
    let Ok(Parsed {
        action: Action::Start(p),
        ..
    }) = parse(&["start", "-de", "1", "hour", "30", "minutes"])
    else {
        panic!()
    };
    assert!(p.kinds.display && p.kinds.lid_closed);
    assert_eq!(p.when, d(5400));
    assert_eq!(p.command, None);
    let (kind, text) = error(&["start", "make"]);
    assert_eq!(kind, ErrorKind::ValueValidation);
    assert!(text.contains("'make' is not a duration"), "{text}");
    assert!(matches!(
        parse(&["stop", "--all"]).unwrap().action,
        Action::Stop(a) if a.all && a.id.is_none()
    ));
    assert_eq!(
        error(&["stop", "1", "--all"]).0,
        ErrorKind::ArgumentConflict
    );
}
