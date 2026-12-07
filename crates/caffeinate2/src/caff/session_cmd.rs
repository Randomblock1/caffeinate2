//! Detached sessions: `caff start` runs `caff __session` in a new session (no terminal, stdin
//! and stdout on a pipe back to `start`), which takes its holds as a foreground run would,
//! records itself as `<id>.json` in the user's `sessions` directory (`caffeinate2_core::sessions`)
//! and tells `start` its id; `caff list` reads the records and `caff stop` sends SIGTERM to their
//! processes.

use std::ffi::OsString;
use std::fmt::Write as _;
use std::fs;
use std::io::{self, Read};
use std::process::ExitCode;

use jiff::Timestamp;
use jiff::tz::TimeZone;

use super::cli::{ListArgs, SESSION, StopArgs};
use super::parse::Plan;
use super::run;
use caffeinate2_core::context::Context;
use caffeinate2_core::duration::{self, When};
use caffeinate2_core::sessions::{self, Record, create, micros, record_path, records};
use caffeinate2_sys::kind::{self, Kind};
use caffeinate2_sys::{log, spawn};
use libcaff::ProcessInfo;

fn now_secs() -> i64 {
    Timestamp::now().as_second()
}

/// The command's words, joined by spaces, for display.
fn join_lossy(words: &[OsString]) -> String {
    words
        .iter()
        .map(|w| w.to_string_lossy())
        .collect::<Vec<_>>()
        .join(" ")
}

/// What `plan` keeps awake, in words, in `caff`'s creation order.
fn keeps(plan: &Plan) -> Vec<String> {
    let mut words: Vec<String> = plan
        .kinds
        .iokit()
        .into_iter()
        .map(|k: Kind| kind::info(k).row_label.to_owned())
        .collect();
    if plan.kinds.lid_closed {
        words.push("Lid-Closed Mode".to_owned());
    }
    words
}

/// `caff start`: runs `caff __session` with the same arguments, detached, and reports its id
/// once it holds; its start errors reach this terminal, and its status is ours when it fails.
#[must_use]
pub fn start(argv: &[OsString], quiet: bool) -> ExitCode {
    let exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => return fail(&format!("caff: cannot find caff itself: {e}\n")),
    };
    let words = session_args(argv);
    let (mut reader, writer) = match io::pipe() {
        Ok(pair) => pair,
        Err(e) => return fail(&format!("caff: {e}\n")),
    };
    let writer = std::os::fd::OwnedFd::from(writer);
    let stdio = spawn::reserve_stdio();
    let mut builder = spawn::SpawnBuilder::new(
        std::iter::once(exe.as_os_str()).chain(words.iter().map(OsString::as_os_str)),
    )
    .setsid(true)
    .dev_null(0)
    .dup2(std::os::fd::AsRawFd::as_raw_fd(&writer), 1);
    builder = if stdio.open[2] {
        builder.inherit(2)
    } else {
        builder.dev_null(2)
    };
    let pid = match builder.spawn() {
        Ok(pid) => pid,
        Err(e) => return fail(&format!("caff: cannot start the session: {e}\n")),
    };
    drop(writer);
    let mut said = String::new();
    let _ = reader.read_to_string(&mut said);
    match said.trim().parse::<u32>() {
        Ok(id) if quiet => {
            let _ = log::write_stdout(format!("{id}\n").as_bytes());
            ExitCode::SUCCESS
        }
        Ok(id) => {
            let _ = log::write_stdout(
                format!("Started session {id} (pid {pid}). Stop it with: caff stop {id}\n")
                    .as_bytes(),
            );
            ExitCode::SUCCESS
        }
        // It ended before it held: it said why on stderr; pass its status on.
        Err(_) => match spawn::wait_exit(pid) {
            Ok(0) => fail("caff: the session ended as soon as it started\n"),
            Ok(code) => ExitCode::from(u8::try_from(code).unwrap_or(1)),
            Err(e) => fail(&format!("caff: {e}\n")),
        },
    }
}

/// `argv` without `argv[0]`, with the `start` word replaced by `__session` (the global options
/// around it kept).
fn session_args(argv: &[OsString]) -> Vec<OsString> {
    let mut out: Vec<OsString> = argv.iter().skip(1).cloned().collect();
    if let Some(at) = super::parse::subcommand_at(&out) {
        out[at] = OsString::from(SESSION);
    }
    out
}

/// The detached session: holds as `plan` says, records itself once it does, and removes its
/// record when it ends.
#[must_use]
pub fn session(plan: &Plan, ctx: &Context) -> i32 {
    let dir = ctx.user.sessions.clone();
    let mut id = None;
    let mut ready = || {
        let me = std::process::id().cast_signed();
        let Some(started_us) = ProcessInfo::of(me).and_then(|p| p.started).and_then(micros) else {
            log::write_stderr(b"caff: cannot read this process's start time\n");
            return false;
        };
        let since = now_secs();
        let ends = plan.when.map(|w| {
            since
                + i64::try_from(match w {
                    When::Duration(s) => s,
                    When::Deadline(c) => duration::secs_until_local(c),
                })
                .unwrap_or(i64::MAX / 2)
        });
        let record = Record {
            id: 0,
            pid: me,
            started_us,
            since,
            ends,
            wait: plan.wait,
            keeps: keeps(plan),
            command: plan.command.as_ref().map(|words| join_lossy(words)),
        };
        match create(&dir, record) {
            Ok(n) => {
                id = Some(n);
                let _ = log::write_stdout(format!("{n}\n").as_bytes());
                // Lets go of `start`'s pipe and the terminal: from here on nobody reads us.
                let _ = spawn::detach_stdio();
                true
            }
            Err(e) => {
                let line = format!("caff: {}: {e}\n", dir.display());
                log::write_stderr(line.as_bytes());
                false
            }
        }
    };
    let status = run::run_with(plan, Some(ctx), Some(&mut ready));
    if let Some(n) = id {
        let _ = fs::remove_file(record_path(&dir, n));
    }
    status
}

/// `caff list`.
#[must_use]
pub fn list(args: &ListArgs, ctx: &Context) -> ExitCode {
    let all = records(&ctx.user.sessions);
    let text = if args.json {
        match serde_json::to_string(&all) {
            Ok(j) => format!("{j}\n"),
            Err(e) => return fail(&format!("caff: {e}\n")),
        }
    } else {
        table(&all, Timestamp::now(), &TimeZone::system())
    };
    match log::write_stdout(text.as_bytes()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::from(1),
    }
}

/// The human list.
fn table(all: &[Record], now: Timestamp, tz: &TimeZone) -> String {
    if all.is_empty() {
        return "No sessions are running.\n".to_owned();
    }
    let at = |secs: i64| {
        Timestamp::from_second(secs)
            .map_or_else(|_| "?".to_owned(), |t| duration::local_time(t, now, tz))
    };
    let rows: Vec<[String; 5]> = all
        .iter()
        .map(|r| {
            let ends = match (r.ends, r.wait) {
                (Some(e), _) => at(e),
                (None, Some(pid)) => format!("when {pid} exits"),
                (None, None) => "when stopped".to_owned(),
            };
            [
                r.id.to_string(),
                r.pid.to_string(),
                at(r.since),
                ends,
                r.keeps.join(", "),
            ]
        })
        .collect();
    let head = ["ID", "PID", "SINCE", "ENDS", "KEEPS AWAKE"];
    let width = |i: usize| {
        rows.iter()
            .map(|r| r[i].chars().count())
            .chain([head[i].len()])
            .max()
            .unwrap_or(0)
    };
    let widths: Vec<usize> = (0..4).map(width).collect();
    let mut s = String::new();
    for row in std::iter::once(head.map(str::to_owned)).chain(rows) {
        for (i, w) in widths.iter().enumerate() {
            let _ = write!(s, "{:<w$}  ", row[i]);
        }
        let _ = writeln!(s, "{}", row[4]);
    }
    s
}

/// `caff stop`.
#[must_use]
pub fn stop(args: &StopArgs, ctx: &Context, quiet: bool) -> ExitCode {
    let all = records(&ctx.user.sessions);
    let targets: Vec<&Record> = match (args.id, args.all) {
        (Some(id), _) => match all.iter().find(|r| r.id == id) {
            Some(r) => vec![r],
            None => return fail(&format!("caff: no session {id} is running (caff list)\n")),
        },
        (None, true) => all.iter().collect(),
        (None, false) => match all.as_slice() {
            [one] => vec![one],
            [] => return fail("caff: no sessions are running\n"),
            _ => {
                log::write_stderr(
                    b"error: several sessions are running; name one (caff list) or use --all\n",
                );
                return ExitCode::from(2);
            }
        },
    };
    let mut status = ExitCode::SUCCESS;
    for r in targets {
        match sessions::stop(r) {
            Ok(()) => {
                if !quiet {
                    let _ = log::write_stdout(format!("Stopped session {}.\n", r.id).as_bytes());
                }
            }
            Err(e) => {
                let line = format!("caff: session {} (pid {}): {e}\n", r.id, r.pid);
                log::write_stderr(line.as_bytes());
                status = ExitCode::from(1);
            }
        }
    }
    status
}

fn fail(text: &str) -> ExitCode {
    log::write_stderr(text.as_bytes());
    ExitCode::from(1)
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use jiff::Timestamp;
    use jiff::tz::TimeZone;

    use super::{Record, session_args, table};

    fn record(pid: i32, started_us: i64) -> Record {
        Record {
            id: 0,
            pid,
            started_us,
            since: 1_800_000_000,
            ends: Some(1_800_003_600),
            wait: None,
            keeps: vec!["idle sleep".into()],
            command: None,
        }
    }

    #[test]
    fn the_session_reruns_start_s_arguments() {
        let argv: Vec<OsString> = ["caff", "-q", "start", "-d", "2h"]
            .into_iter()
            .map(OsString::from)
            .collect();
        assert_eq!(
            session_args(&argv),
            ["-q", "__session", "-d", "2h"].map(OsString::from)
        );
    }

    #[test]
    fn the_table_aligns_its_columns() {
        let mut a = record(4242, 0);
        a.id = 1;
        let mut b = record(77, 0);
        b.id = 12;
        b.ends = None;
        b.keeps = vec!["display".into(), "Lid-Closed Mode".into()];
        let now = Timestamp::from_second(1_800_000_100).unwrap();
        let text = table(&[a, b], now, &TimeZone::UTC);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 3, "{text}");
        assert!(
            lines[0].starts_with("ID  PID   SINCE  ENDS          KEEPS AWAKE"),
            "{text}"
        );
        assert!(
            lines[2].ends_with("when stopped  display, Lid-Closed Mode"),
            "{text}"
        );
        assert_eq!(
            table(&[], now, &TimeZone::UTC),
            "No sessions are running.\n"
        );
    }
}
