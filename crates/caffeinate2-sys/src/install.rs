//! The child processes of the installer and the login item (`sudo`, `osascript`, the install
//! source, `launchctl`, and the root side's `launchctl`, `dscl` and `dseditgroup`): a
//! `spawn::SpawnBuilder` of an absolute path that gets fds 0, 1 and 2 and nothing else, with the
//! signals this process ignores back at `SIG_DFL`, then `waitpid`, capturing output on request.
//! Only the tests' harness calls libc directly.

#![allow(
    unsafe_code,
    reason = "FFI module: listed in crates/unsafe-allowlist.txt"
)]

use std::ffi::{OsStr, c_int};
use std::io::{self, Read};
use std::os::fd::{AsRawFd, OwnedFd};

use super::signal::switched_to_ignore;
use super::spawn::{self, SpawnBuilder};

pub use super::spawn::Env;

/// Where a child's fd 1 or 2 goes. Its fd 0 is always the caller's, or closed when the caller's
/// is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Output {
    /// The caller's own fd (closed when it is): `sudo`'s prompt and the root side's lines reach
    /// the terminal.
    Inherit,
    /// `/dev/null`.
    Null,
    /// A pipe this process reads to its end. When fds 1 and 2 both capture they share it.
    Capture,
}

/// How a child ended, and what it wrote to the captured fds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finished {
    /// The exit status, or 128 plus the signal that ended it.
    pub status: i32,
    /// What the child wrote to the [`Output::Capture`] fds; empty when none captures.
    pub output: Vec<u8>,
}

/// Runs `argv` (`argv[0]` an absolute path, never looked up in `PATH`) with `env` and only fds 0-2,
/// and waits for it. The child gets those of fds 0-2 that `spawn::reserve_stdio` recorded as open
/// (in caff, at the start of `main`), so one closed when caff started stays closed rather than
/// becoming caff's `/dev/null` placeholder.
/// SIGPIPE and the signals this process switched to `SIG_IGN` ([`switched_to_ignore`]) are at
/// `SIG_DFL` in the child, as if this process had not touched them. SIGPIPE is reset even when it
/// was inherited ignored, since std's runtime ignores it too and the two cannot be told apart; any
/// other signal inherited ignored stays ignored.
///
/// # Errors
/// `InvalidInput` for an empty `argv`, a relative `argv[0]` or a NUL byte in an argument or
/// entry; otherwise the errno of `pipe`, `posix_spawn` (for example `ENOENT`) or `waitpid`.
pub fn run(argv: &[&OsStr], env: Env<'_>, stdout: Output, stderr: Output) -> io::Result<Finished> {
    let mut builder = SpawnBuilder::new(argv.iter().copied())
        .env(env)
        .sigdef(switched_to_ignore().with(libc::SIGPIPE));
    // Before the pipe: the record fills a closed 0-2, so the pipe cannot take one.
    let stdio = spawn::reserve_stdio();
    let pipe = if stdout == Output::Capture || stderr == Output::Capture {
        let (reader, writer) = io::pipe()?;
        let reader = spawn::above_stdio(OwnedFd::from(reader))?;
        let writer = spawn::above_stdio(OwnedFd::from(writer))?;
        Some((io::PipeReader::from(reader), writer))
    } else {
        None
    };
    // A closed fd is left out, so it is closed in the child as it is here: `addinherit_np` of a
    // closed fd fails the whole spawn with `EBADF`.
    let passed = |fd: c_int| {
        usize::try_from(fd).is_ok_and(|i| stdio.open.get(i) == Some(&true)) && spawn::is_open(fd)
    };
    if passed(0) {
        builder = builder.inherit(0);
    }
    for (fd, how) in [(1, stdout), (2, stderr)] {
        builder = match (how, &pipe) {
            (Output::Capture, Some((_, writer))) => builder.dup2(writer.as_raw_fd(), fd),
            (Output::Null, _) => builder.dev_null(fd),
            _ if passed(fd) => builder.inherit(fd),
            _ => builder,
        };
    }
    let pid = builder.spawn()?;
    let mut output = Vec::new();
    if let Some((mut reader, writer)) = pipe {
        // Our copy of the write end must go, or the read below never sees the end.
        drop(writer);
        // A read error leaves what was read; the status still comes from `waitpid`.
        let _ = reader.read_to_end(&mut output);
    }
    Ok(Finished {
        status: spawn::wait_exit(pid)?,
        output,
    })
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::fs::File;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    use super::{Env, Finished, Output, io, run};

    fn sh(script: &str, stdout: Output, stderr: Output) -> Finished {
        run(
            &[OsStr::new("/bin/sh"), OsStr::new("-c"), OsStr::new(script)],
            Env::Inherit,
            stdout,
            stderr,
        )
        .unwrap()
    }

    /// A duplicate of `/dev/null` without `FD_CLOEXEC`, as a leaked hold socket would be.
    fn inheritable() -> OwnedFd {
        let null = File::open("/dev/null").unwrap();
        // SAFETY:
        // Operation: `dup(fildes)` (dup(2)).
        // Contract: none on memory; `fildes` should be open.
        // Evidence: LOCAL FACT: `null` is an open `File` alive for the call.
        // Postcondition: a new fd without `FD_CLOEXEC`, or -1.
        let fd = unsafe { libc::dup(null.as_raw_fd()) };
        assert!(fd > 2, "dup failed");
        // SAFETY:
        // Operation: `OwnedFd::from_raw_fd(fd)`.
        // Contract (std): `fd` must be open and owned by nothing else.
        // Evidence: POSTCONDITION of `dup` above: `fd` is new (checked > 2) and nothing else
        // knows it.
        unsafe { OwnedFd::from_raw_fd(fd) }
    }

    // No descriptor leaks: the child sees fds 0, 1 and 2 and none of the caller's other
    // fds, even ones without FD_CLOEXEC. std's Command, the control, passes them.
    #[test]
    fn spawn_rule_only_fds_0_to_2_reach_the_child() {
        let open: Vec<OwnedFd> = (0..3).map(|_| inheritable()).collect();
        let nums: Vec<String> = open.iter().map(|fd| fd.as_raw_fd().to_string()).collect();
        let script = format!(
            "for fd in 0 1 2 {}; do if [ -e /dev/fd/$fd ]; then echo $fd; fi; done",
            nums.join(" ")
        );
        let ran = sh(&script, Output::Capture, Output::Inherit);
        assert_eq!(ran.status, 0);
        assert_eq!(String::from_utf8(ran.output).unwrap(), "0\n1\n2\n");

        let control = std::process::Command::new("/bin/sh")
            .args(["-c", &script])
            .output()
            .unwrap();
        let seen = String::from_utf8(control.stdout).unwrap();
        for n in &nums {
            assert!(
                seen.lines().any(|l| l == n),
                "control did not see fd {n}: {seen}"
            );
        }
    }

    // `Output::Null` is `/dev/null` in the child, never the caller's own fd.
    #[test]
    fn null_is_dev_null_in_the_child() {
        let fd1 = sh(
            "if [ /dev/fd/1 -ef /dev/null ]; then echo null >&2; else echo other >&2; fi",
            Output::Null,
            Output::Capture,
        );
        assert_eq!(fd1.output, b"null\n");
        let fd2 = sh(
            "if [ /dev/fd/2 -ef /dev/null ]; then echo null; else echo other; fi",
            Output::Capture,
            Output::Null,
        );
        assert_eq!(fd2.output, b"null\n");
    }

    const STDIO_CLOSED: &str = "CAFFEINATE2_SPAWN_STDIO_CLOSED";
    const STDIO_CLOSED_TEST: &str =
        "install::tests::spawn_rule_the_pipe_never_takes_a_closed_fd_0_to_2";

    // caff is `no_main`, so it can run with fd 0 or 2 closed, and the capture pipe would
    // take those numbers and reach the child as its stdin and stderr. The child must see them
    // closed, as the caller has them, and the spawn must not fail over them (`addinherit_np` of a
    // closed fd is `EBADF`). std's `main` reopens closed fds on `/dev/null`, so the test re-runs
    // itself in a child that closes fds 0 and 2 first.
    #[test]
    #[expect(
        clippy::exit,
        reason = "the child must exit before libtest writes to its closed fds"
    )]
    fn spawn_rule_the_pipe_never_takes_a_closed_fd_0_to_2() {
        use std::io::Write;
        if std::env::var_os(STDIO_CLOSED).is_some() {
            // SAFETY:
            // Operation: `close(0)` (close(2)).
            // Contract: no memory precondition. I/O safety (std `io` docs): code closes only fds
            // it owns, since a closed number can be reused under its owner. Fd 0 is the
            // process's stdin, used only through `std::io::stdin()`.
            // Evidence: LOCAL FACT: this child process runs only this test (`--exact`, one
            // thread), which never calls `stdin()` and ends in `process::exit` below, so no code
            // acts on fd 0 as stdin after this; the next fd to take the number is `run`'s own.
            unsafe { libc::close(0) };
            // SAFETY:
            // Operation: `close(2)` (close(2)).
            // Contract: as for fd 0; fd 2 is used only through `std::io::stderr()` and the
            // panic message.
            // Evidence: LOCAL FACT: as for fd 0; nothing below panics or writes to stderr (the
            // result goes to stdout and the exit status).
            unsafe { libc::close(2) };
            let code = match run(
                &[
                    OsStr::new("/bin/sh"),
                    OsStr::new("-c"),
                    OsStr::new(
                        "for fd in 0 2; do if [ -e /dev/fd/$fd ]; then echo $fd; fi; done; echo end",
                    ),
                ],
                Env::Inherit,
                Output::Capture,
                Output::Inherit,
            ) {
                Ok(ran) => {
                    let _ = std::io::stdout().write_all(&ran.output);
                    if ran.output == b"end\n" { 40 } else { 41 }
                }
                Err(e) => {
                    let _ = writeln!(std::io::stdout(), "run: {e}");
                    42
                }
            };
            std::process::exit(code);
        }
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", STDIO_CLOSED_TEST, "--test-threads=1"])
            .env(STDIO_CLOSED, "1")
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
            .unwrap();
        assert_eq!(
            child.status.code(),
            Some(40),
            "{}",
            String::from_utf8_lossy(&child.stdout)
        );
    }

    const SIGNALS: &str = "CAFFEINATE2_SPAWN_SIGNALS";
    const SIGNALS_TEST: &str =
        "install::tests::spawn_rule_the_signals_this_process_ignores_are_default_in_the_child";

    // An ignored signal stays ignored across exec, so osascript or launchctl spawned by the tray,
    // which ignores TERM, INT and HUP to watch them on a kqueue, would ignore them too. Those, and
    // SIGPIPE (which std's runtime ignores), are `SIG_DFL` in the child; HUP inherited ignored
    // (`nohup`) stays ignored although this process ignores it again, as the tray does. The test
    // re-runs itself under nohup, so the dispositions it sets do not reach the other tests; TERM
    // and INT start at `SIG_DFL` there even if this test inherited them ignored (`trap '' TERM`, a
    // background job of sh).
    #[test]
    #[expect(
        clippy::exit,
        reason = "the child reports through its status, without libtest's output"
    )]
    fn spawn_rule_the_signals_this_process_ignores_are_default_in_the_child() {
        use std::io::Write;
        if std::env::var_os(SIGNALS).is_some() {
            let ran = |signal: &str| {
                let script = format!("kill -{signal} $$; echo alive");
                run(
                    &[OsStr::new("/bin/sh"), OsStr::new("-c"), OsStr::new(&script)],
                    Env::Inherit,
                    Output::Capture,
                    Output::Null,
                )
                .map(|f| (f.status, f.output))
            };
            let setup = || -> io::Result<()> {
                crate::signal::set_default(libc::SIGTERM)?;
                crate::signal::set_default(libc::SIGINT)?;
                if crate::signal::disposition(libc::SIGHUP)? != crate::signal::Disposition::Ignore {
                    return Err(io::Error::other("nohup did not ignore HUP"));
                }
                for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
                    crate::signal::ignore_signal(signal)?;
                }
                Ok(())
            };
            let got =
                setup().and_then(|()| Ok([ran("TERM")?, ran("INT")?, ran("PIPE")?, ran("HUP")?]));
            let want = [
                (128 + libc::SIGTERM, Vec::new()),
                (128 + libc::SIGINT, Vec::new()),
                (128 + libc::SIGPIPE, Vec::new()),
                (0, b"alive\n".to_vec()),
            ];
            let code = match got {
                Ok(got) if got == want => 40,
                other => {
                    let _ = writeln!(std::io::stdout(), "{other:?}");
                    41
                }
            };
            std::process::exit(code);
        }
        let child = std::process::Command::new("/usr/bin/nohup")
            .arg(std::env::current_exe().unwrap())
            .args(["--exact", SIGNALS_TEST, "--test-threads=1"])
            .env(SIGNALS, "1")
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
            .unwrap();
        assert_eq!(
            child.status.code(),
            Some(40),
            "{}",
            String::from_utf8_lossy(&child.stdout)
        );
    }

    #[test]
    fn null_capture_and_exit_status() {
        let ran = sh(
            "echo out; echo err >&2; exit 3",
            Output::Null,
            Output::Capture,
        );
        assert_eq!(
            ran,
            Finished {
                status: 3,
                output: b"err\n".to_vec()
            }
        );
        let both = sh("echo out; echo err >&2", Output::Capture, Output::Capture);
        assert_eq!(both.output, b"out\nerr\n");
        let none = sh("echo out", Output::Null, Output::Null);
        assert_eq!(
            none,
            Finished {
                status: 0,
                output: Vec::new()
            }
        );
    }

    #[test]
    fn a_signal_is_128_plus_its_number() {
        let ran = sh("kill -TERM $$", Output::Null, Output::Null);
        assert_eq!(ran.status, 128 + libc::SIGTERM);
    }

    // The root side's children get exactly the given environment.
    #[test]
    fn only_the_given_environment() {
        let ran = run(
            &[OsStr::new("/usr/bin/env")],
            Env::Only(&["PATH=/usr/bin:/bin:/usr/sbin:/sbin", "X=1"]),
            Output::Capture,
            Output::Null,
        )
        .unwrap();
        assert_eq!(
            String::from_utf8(ran.output).unwrap(),
            "PATH=/usr/bin:/bin:/usr/sbin:/sbin\nX=1\n"
        );
    }

    // External tools by absolute path only; nothing is looked up in PATH.
    #[test]
    fn relative_programs_and_missing_ones_are_errors() {
        let e = run(
            &[OsStr::new("sh")],
            Env::Inherit,
            Output::Null,
            Output::Null,
        )
        .unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::InvalidInput);
        let e = run(&[], Env::Inherit, Output::Null, Output::Null).unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::InvalidInput);
        let e = run(
            &[OsStr::new("/nonexistent-caffeinate2-tool")],
            Env::Inherit,
            Output::Null,
            Output::Null,
        )
        .unwrap_err();
        assert_eq!(e.raw_os_error(), Some(libc::ENOENT));
        let e = run(
            &[OsStr::new("/bin/echo"), OsStr::new("a\0b")],
            Env::Inherit,
            Output::Null,
            Output::Null,
        )
        .unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::InvalidInput);
    }
}
