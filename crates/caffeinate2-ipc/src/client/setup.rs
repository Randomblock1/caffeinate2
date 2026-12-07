//! `install(&Instance, Elevation)` and `uninstall(&Instance, Elevation)`: finding the install
//! source, the pre-checks, and running it through `sudo` (`Terminal`) or `osascript`
//! (`AdminDialog`), mapping the outcome to `InstallOutcome` and `InstallError`.
//!
//! The pre-checks, none of which asks for a password:
//! - P1: the install source `S` exists, or the answer is "not found next to `<exe>`", exit 1.
//! - P2: the installed plist has the exact bytes, the installed binary hashes the same as `S`,
//!   and the running helper greets with this client's build id and answers a status: already
//!   installed, current and healthy, exit 0.
//! - P3: `caff` not as root with stdin not a terminal runs no sudo: "Run this in a terminal",
//!   exit 1. Agents cannot install silently.
//!
//! The pre-checks gather [`Facts`], the pure [`plan`] picks the one child to run or the answer
//! without one, and [`execute`] runs it. Every child (`sudo`, `osascript`, the install source) is
//! spawned with `POSIX_SPAWN_CLOEXEC_DEFAULT` and only fds 0-2 passed, so no hold socket of the
//! caller leaks into it.

use std::ffi::{OsStr, OsString};
use std::io::IsTerminal;
use std::path::{Path, PathBuf};

use super::query::{check, install_source};
use super::session::GREETING_TIMEOUT;
use super::types::{ClientError, Elevation, InstallError, InstallOutcome};
use crate::plist::plist;
use crate::proto::BUILD_ID;
use caffeinate2_sys::install::{Env, Output, run};
use caffeinate2_sys::paths::{Instance, InstanceKind};
use caffeinate2_sys::{log, sha256, user};

/// The whole environment of the root side's children and of the euid-0 run.
const ROOT_ENV: &[&str] = &["PATH=/usr/bin:/bin:/usr/sbin:/sbin"];
const SUDO: &str = "/usr/bin/sudo";
const OSASCRIPT: &str = "/usr/bin/osascript";
/// osascript's error number for a dismissed dialog.
const USER_CANCELED: i32 = -128;

/// Installs or updates the helper for `inst`.
///
/// After P1-P3, which ask no password, runs `S install`: under `sudo` for [`Elevation::Terminal`]
/// (directly when euid is already 0), or through `osascript … with administrator privileges` for
/// [`Elevation::AdminDialog`]. The DEV `S install` runs unelevated and exits 64.
///
/// Who prints: with `Terminal` the child inherits fds 0-2, so the root side's lines reach the
/// terminal directly, and this function writes the pre-sudo banner to stderr first. P1 and P3 come
/// back as `Failed.message` and P2 as `Ok(AlreadyCurrent)`, for the caller to print. With
/// `AdminDialog` nothing is printed.
///
/// # Errors
/// `Cancelled` when the dialog is dismissed; `Failed` with the installer's exit status and last
/// stderr line (possibly empty with `Terminal`, whose stderr already reached the terminal), or
/// with status 1 and the P1 or P3 text; `Client` when a client step failed before the installer
/// ran.
pub fn install(inst: &Instance, how: Elevation) -> Result<InstallOutcome, InstallError> {
    let facts = Facts::gather(inst, Verb::Install);
    match plan(inst, how, Verb::Install, &facts) {
        Plan::Done(result) => result,
        Plan::Run(child) => execute(&child).map(|()| InstallOutcome::Installed),
    }
}

/// Removes the helper for `inst`: `/usr/bin/sudo --
/// /Library/PrivilegedHelperTools/caffeinate2-helper uninstall` (the osascript form for
/// `AdminDialog`), or `S uninstall` when that file is missing. Live holds end with `END shutdown`.
/// Printing follows [`install`].
///
/// # Errors
/// As [`install`].
pub fn uninstall(inst: &Instance, how: Elevation) -> Result<(), InstallError> {
    let facts = Facts::gather(inst, Verb::Uninstall);
    match plan(inst, how, Verb::Uninstall, &facts) {
        Plan::Done(result) => result.map(|_| ()),
        Plan::Run(child) => execute(&child),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verb {
    Install,
    Uninstall,
}

impl Verb {
    const fn word(self) -> &'static str {
        match self {
            Verb::Install => "install",
            Verb::Uninstall => "uninstall",
        }
    }
}

/// What the pre-checks found (P1-P3).
#[derive(Debug, Clone, PartialEq, Eq)]
struct Facts {
    /// The running executable, canonical, for P1's message.
    exe: PathBuf,
    /// `S`, the install source.
    source: Option<PathBuf>,
    /// Uninstall: the root-owned installed binary is a file.
    installed: bool,
    /// P2: the installed plist and binary are what installing would write, and they run.
    current: bool,
    euid: u32,
    /// P3: stdin is a terminal.
    tty: bool,
}

impl Facts {
    fn gather(inst: &Instance, verb: Verb) -> Facts {
        let exe = std::env::current_exe()
            .and_then(|e| e.canonicalize())
            .unwrap_or_else(|_| PathBuf::from("caff"));
        let source = install_source();
        let (installed, current) = match (&inst.kind, verb, &source) {
            (InstanceKind::Prod { binary, .. }, Verb::Uninstall, _) => (binary.is_file(), false),
            (InstanceKind::Prod { plist, binary, .. }, Verb::Install, Some(s)) => {
                (false, is_current(inst, plist, binary, s))
            }
            _ => (false, false),
        };
        Facts {
            exe,
            source,
            installed,
            current,
            euid: user::euid(),
            tty: std::io::stdin().is_terminal(),
        }
    }
}

/// P2. The cheap file checks go first, so an absent helper costs no connect. The binaries are
/// compared by SHA-256 (streamed), the one place outside the installer that hashes them; the
/// running helper by its build id, which is what [`super::verdict`] calls stale, and by its answer
/// to a status request, so a helper that greets but is wedged is reinstalled rather than called
/// current.
fn is_current(inst: &Instance, installed_plist: &Path, installed: &Path, source: &Path) -> bool {
    let same_plist = plist(inst).is_some_and(|want| {
        std::fs::read(installed_plist).is_ok_and(|have| have == want.as_bytes())
    });
    let same_binary = || {
        matches!(
            (sha256::file_hex(installed), sha256::file_hex(source)),
            (Ok(a), Ok(b)) if a == b
        )
    };
    same_plist && same_binary() && check(inst, GREETING_TIMEOUT).is_ok_and(|g| g.build == BUILD_ID)
}

/// The one child to run.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Child {
    argv: Vec<OsString>,
    /// Written to stderr just before (the pre-sudo banner).
    banner: Option<String>,
    /// The child runs as root without sudo (euid 0): the I1 environment.
    as_root: bool,
    /// Stderr is read (and stdout dropped) rather than passed through: nothing is printed.
    quiet: bool,
    /// Stderr is osascript's: `-128` is a cancel and the message is unwrapped.
    dialog: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Plan {
    Done(Result<InstallOutcome, InstallError>),
    Run(Child),
}

/// Who runs what, after P1-P3. The uninstall target is the root-owned binary when it is installed,
/// so no user-writable code runs as root; P3 holds for it too.
fn plan(inst: &Instance, how: Elevation, verb: Verb, facts: &Facts) -> Plan {
    let target = match (&inst.kind, verb) {
        (InstanceKind::Prod { binary, .. }, Verb::Uninstall) if facts.installed => {
            Some(binary.clone())
        }
        _ => facts.source.clone(),
    };
    // P1: no `S`, no password.
    let Some(target) = target else {
        return failed(format!(
            "caffeinate2-helper not found next to {}; reinstall caffeinate2",
            facts.exe.display()
        ));
    };
    let word = verb.word();
    let direct = |as_root| {
        Plan::Run(Child {
            argv: vec![target.clone().into_os_string(), word.into()],
            banner: None,
            as_root,
            quiet: how == Elevation::AdminDialog,
            dialog: false,
        })
    };
    let InstanceKind::Prod { binary, .. } = &inst.kind else {
        // The DEV `S install` runs unelevated, exits 64 and installs nothing.
        return direct(false);
    };
    // P2: already current.
    if verb == Verb::Install && facts.current {
        return Plan::Done(Ok(InstallOutcome::AlreadyCurrent));
    }
    if facts.euid == 0 {
        return direct(true);
    }
    match how {
        Elevation::Terminal => {
            // P3: agents cannot install silently.
            if !facts.tty {
                return failed(format!(
                    "Run this in a terminal: sudo {} {word}",
                    sh_single_quote(&target.to_string_lossy())
                ));
            }
            let mut argv: Vec<OsString> = vec![SUDO.into()];
            let mut banner = None;
            if verb == Verb::Install {
                argv.extend([
                    "-p".into(),
                    "Password for %u, to install caffeinate2-helper: ".into(),
                ]);
                banner = Some(format!(
                    "caffeinate2 needs administrator rights to install its helper:\n  {} → {}\n",
                    target.display(),
                    binary.display()
                ));
            }
            argv.extend(["--".into(), target.into_os_string(), word.into()]);
            Plan::Run(Child {
                argv,
                banner,
                as_root: false,
                quiet: false,
                dialog: false,
            })
        }
        Elevation::AdminDialog => {
            let command = applescript_escape(&format!(
                "{} {word}",
                sh_single_quote(&target.to_string_lossy())
            ));
            let prompt = applescript_escape(match verb {
                Verb::Install => {
                    "caffeinate2 wants to install its helper so lid-closed mode can keep your Mac awake with the lid closed."
                }
                Verb::Uninstall => "caffeinate2 wants to remove its helper.",
            });
            let script = format!(
                "do shell script \"{command}\" with prompt \"{prompt}\" with administrator privileges"
            );
            Plan::Run(Child {
                argv: vec![OSASCRIPT.into(), "-e".into(), script.into()],
                banner: None,
                as_root: false,
                quiet: true,
                dialog: true,
            })
        }
    }
}

fn failed(message: String) -> Plan {
    Plan::Done(Err(InstallError::Failed { status: 1, message }))
}

fn execute(child: &Child) -> Result<(), InstallError> {
    if let Some(banner) = &child.banner {
        log::write_stderr(banner.as_bytes());
    }
    let argv: Vec<&OsStr> = child.argv.iter().map(OsString::as_os_str).collect();
    let env = if child.as_root {
        Env::Only(ROOT_ENV)
    } else {
        Env::Inherit
    };
    let (stdout, stderr) = if child.quiet {
        (Output::Null, Output::Capture)
    } else {
        (Output::Inherit, Output::Inherit)
    };
    let done = run(&argv, env, stdout, stderr).map_err(|e| {
        InstallError::Client(ClientError::Io(format!("{}: {e}", child.argv[0].display())))
    })?;
    outcome(child, done.status, &String::from_utf8_lossy(&done.output))
}

/// The installer's end as `install`'s result.
fn outcome(child: &Child, status: i32, stderr: &str) -> Result<(), InstallError> {
    if status == 0 {
        return Ok(());
    }
    if child.dialog {
        let (number, message) = dialog_error(stderr);
        if number == Some(USER_CANCELED) {
            return Err(InstallError::Cancelled);
        }
        return Err(InstallError::Failed {
            status: number.unwrap_or(status),
            message,
        });
    }
    Err(InstallError::Failed {
        status,
        message: last_line(stderr).to_owned(),
    })
}

/// osascript's last line `<range>: execution error: <text> (<number>)`. For `do shell script`
/// the number is the command's exit status and the text its stderr, lines joined by `\r`; the
/// message is the last of those lines, the installer's own last stderr line.
fn dialog_error(stderr: &str) -> (Option<i32>, String) {
    let line = last_line(stderr);
    let text = line
        .split_once("execution error: ")
        .map_or(line, |(_, rest)| rest);
    let (text, number) = match text.strip_suffix(')').and_then(|t| t.rsplit_once(" (")) {
        Some((before, n)) if n.parse::<i32>().is_ok() => (before, n.parse().ok()),
        _ => (text, None),
    };
    (number, last_line(&text.replace('\r', "\n")).to_owned())
}

fn last_line(text: &str) -> &str {
    text.lines()
        .rev()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("")
}

/// Wraps `s` in single quotes for a shell command, escaping embedded single quotes.
fn sh_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Escapes `s` for an `AppleScript` string literal: backslash and double quote, and a line feed
/// or carriage return as `\n` and `\r`, which a literal cannot hold raw (a path may contain
/// either).
fn applescript_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::path::{Path, PathBuf};

    use super::{
        Child, Facts, Plan, Verb, applescript_escape, dialog_error, execute, outcome, plan,
        sh_single_quote,
    };
    use crate::client::{Elevation, InstallError, InstallOutcome};
    use caffeinate2_sys::paths::{Instance, InstanceKind};

    const S: &str = "/opt/homebrew/Cellar/caffeinate2/1.0.0/libexec/caffeinate2-helper";
    const INSTALLED: &str = "/Library/PrivilegedHelperTools/caffeinate2-helper";

    fn prod() -> Instance {
        Instance {
            socket: PathBuf::from("/nonexistent/s"),
            record: PathBuf::from("/nonexistent/r"),
            kind: InstanceKind::Prod {
                label: "com.randomblock1.caffeinate2.helper",
                plist: PathBuf::from("/nonexistent/p"),
                binary: PathBuf::from(INSTALLED),
            },
        }
    }

    fn facts() -> Facts {
        Facts {
            exe: PathBuf::from("/opt/homebrew/Cellar/caffeinate2/1.0.0/bin/caff"),
            source: Some(PathBuf::from(S)),
            installed: false,
            current: false,
            euid: 501,
            tty: true,
        }
    }

    fn argv(child: &Plan) -> Vec<String> {
        let Plan::Run(c) = child else {
            panic!("no child: {child:?}")
        };
        c.argv
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    fn failed(status: i32, message: &str) -> Plan {
        Plan::Done(Err(InstallError::Failed {
            status,
            message: message.to_owned(),
        }))
    }

    // P1: no `S`, no password: the message and exit 1.
    #[test]
    fn p1_source_not_found() {
        let f = Facts {
            source: None,
            ..facts()
        };
        let want = failed(
            1,
            "caffeinate2-helper not found next to /opt/homebrew/Cellar/caffeinate2/1.0.0/bin/caff; reinstall caffeinate2",
        );
        for how in [Elevation::Terminal, Elevation::AdminDialog] {
            assert_eq!(plan(&prod(), how, Verb::Install, &f), want);
            assert_eq!(plan(&prod(), how, Verb::Uninstall, &f), want);
            let dev = Instance::dev(Path::new("/d"));
            assert_eq!(plan(&dev, how, Verb::Install, &f), want);
        }
    }

    // P2: current means no password and `Ok(AlreadyCurrent)`.
    #[test]
    fn p2_already_current() {
        let f = Facts {
            current: true,
            ..facts()
        };
        for how in [Elevation::Terminal, Elevation::AdminDialog] {
            assert_eq!(
                plan(&prod(), how, Verb::Install, &f),
                Plan::Done(Ok(InstallOutcome::AlreadyCurrent))
            );
        }
    }

    // P2, the facts behind it: current only when the installed plist has the golden bytes, the
    // installed binary is `S`'s bytes, and the helper greets with this build id and answers a
    // status. The files are read first, so a missing or different one costs no connect. A temp
    // PROD-shaped instance and a stand-in helper that greets every connection with the build it is
    // given, then answers the status request or (`answers` false) closes.
    #[test]
    fn p2_current_needs_the_plist_bytes_and_the_build() {
        use std::io::Write;
        use std::os::unix::net::{UnixListener, UnixStream};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex};

        use super::is_current;
        use crate::plist::plist;
        use crate::proto::{
            BUILD_ID, Battery, FrameDecoder, Greeting, Message, Request, Status, frame,
        };
        use caffeinate2_sys::system::ThermalLevel;

        // Short: the socket path must fit `sun_path`.
        let dir = std::env::temp_dir().join(format!("c2p2{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let inst = Instance {
            socket: dir.join("s"),
            record: dir.join("r"),
            kind: InstanceKind::Prod {
                label: "com.randomblock1.caffeinate2.helper",
                plist: dir.join("p.plist"),
                binary: dir.join("b"),
            },
        };
        let installed = dir.join("p.plist");
        let source = dir.join("caffeinate2-helper");
        std::fs::write(&source, "the source's bytes").unwrap();
        let binary = dir.join("b");
        std::fs::write(&binary, "the source's bytes").unwrap();
        let build = BUILD_ID.to_owned();

        // `None` stops the stand-in at its next connection; the flag says whether it answers.
        let greets: Arc<Mutex<Option<(String, bool)>>> =
            Arc::new(Mutex::new(Some((build.clone(), true))));
        let connections = Arc::new(AtomicUsize::new(0));
        let listener = UnixListener::bind(&inst.socket).unwrap();
        let helper = {
            let (greets, connections) = (Arc::clone(&greets), Arc::clone(&connections));
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let Some((build, answers)) = greets.lock().unwrap().clone() else {
                        return;
                    };
                    connections.fetch_add(1, Ordering::SeqCst);
                    let mut stream = stream.unwrap();
                    let greeting = Greeting {
                        build,
                        ..Greeting::ours("prod")
                    };
                    let _ = stream.write_all(&frame(&Message::Hello(greeting)));
                    if !answers {
                        continue;
                    }
                    let mut frames = FrameDecoder::new();
                    let mut buf = [0u8; 256];
                    let body = loop {
                        if let Some(b) = frames.next_frame().unwrap() {
                            break b;
                        }
                        let n = std::io::Read::read(&mut stream, &mut buf).unwrap();
                        frames.push(&buf[..n]).unwrap();
                    };
                    assert_eq!(Request::decode(&body).unwrap(), Request::Status);
                    let status = Status {
                        sleep_disabled: Some(false),
                        owned: false,
                        battery: Battery::Absent,
                        draining: false,
                        thermal: ThermalLevel::Nominal,
                        error: None,
                        unsupported: false,
                        holds: Vec::new(),
                    };
                    let _ = stream.write_all(&frame(&Message::Status(status)));
                }
            })
        };
        let want = plist(&inst).unwrap();

        let current = || is_current(&inst, &installed, &binary, &source);
        assert!(!current(), "no plist");
        std::fs::write(&installed, format!("{want} ")).unwrap();
        assert!(!current(), "another plist");
        std::fs::write(&installed, &want).unwrap();
        std::fs::write(&binary, "an older build").unwrap();
        assert!(!current(), "another binary");
        assert_eq!(
            connections.load(Ordering::SeqCst),
            0,
            "connected without the files"
        );

        std::fs::write(&binary, "the source's bytes").unwrap();
        assert!(current(), "same plist, binary and build");
        *greets.lock().unwrap() = Some(("1.0.0+0".to_owned(), true));
        assert!(!current(), "another build running");
        *greets.lock().unwrap() = Some((build.clone(), false));
        assert!(!current(), "greets but does not answer a status");
        assert_eq!(connections.load(Ordering::SeqCst), 3);

        *greets.lock().unwrap() = None;
        drop(UnixStream::connect(&inst.socket).unwrap());
        helper.join().unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    // P3: `caff` with euid ≠ 0 and stdin not a tty runs no sudo.
    #[test]
    fn p3_no_terminal_no_sudo() {
        let f = Facts {
            tty: false,
            ..facts()
        };
        assert_eq!(
            plan(&prod(), Elevation::Terminal, Verb::Install, &f),
            failed(1, &format!("Run this in a terminal: sudo '{S}' install"))
        );
        let installed = Facts {
            installed: true,
            ..f.clone()
        };
        assert_eq!(
            plan(&prod(), Elevation::Terminal, Verb::Uninstall, &installed),
            failed(
                1,
                &format!("Run this in a terminal: sudo '{INSTALLED}' uninstall")
            )
        );
        // The dialog needs no terminal.
        assert!(matches!(
            plan(&prod(), Elevation::AdminDialog, Verb::Install, &f),
            Plan::Run(_)
        ));
    }

    // Sudo with the prompt, then `S install`; the banner names S and the target.
    #[test]
    fn sec7_1_install_through_sudo() {
        let p = plan(&prod(), Elevation::Terminal, Verb::Install, &facts());
        assert_eq!(
            argv(&p),
            [
                "/usr/bin/sudo",
                "-p",
                "Password for %u, to install caffeinate2-helper: ",
                "--",
                S,
                "install"
            ]
        );
        let Plan::Run(c) = p else { unreachable!() };
        assert_eq!(
            c.banner.as_deref(),
            Some(
                "caffeinate2 needs administrator rights to install its helper:\n  /opt/homebrew/Cellar/caffeinate2/1.0.0/libexec/caffeinate2-helper → /Library/PrivilegedHelperTools/caffeinate2-helper\n"
            )
        );
        assert!(!c.quiet && !c.as_root);
    }

    // Uninstall runs the root-owned binary when it is installed, else S.
    #[test]
    fn sec7_1_uninstall_target() {
        let installed = Facts {
            installed: true,
            ..facts()
        };
        assert_eq!(
            argv(&plan(
                &prod(),
                Elevation::Terminal,
                Verb::Uninstall,
                &installed
            )),
            ["/usr/bin/sudo", "--", INSTALLED, "uninstall"]
        );
        assert_eq!(
            argv(&plan(
                &prod(),
                Elevation::Terminal,
                Verb::Uninstall,
                &facts()
            )),
            ["/usr/bin/sudo", "--", S, "uninstall"]
        );
        let Plan::Run(c) = plan(&prod(), Elevation::Terminal, Verb::Uninstall, &installed) else {
            unreachable!()
        };
        assert_eq!(c.banner, None);
    }

    // With euid 0 (CI) `S install` runs directly, with the I1 environment.
    #[test]
    fn sec7_1_as_root_no_sudo() {
        let f = Facts {
            euid: 0,
            tty: false,
            ..facts()
        };
        let p = plan(&prod(), Elevation::Terminal, Verb::Install, &f);
        assert_eq!(argv(&p), [S, "install"]);
        let Plan::Run(c) = p else { unreachable!() };
        assert!(c.as_root && c.banner.is_none());
    }

    // The admin dialog, with the path sh-quoted, then AppleScript-escaped.
    #[test]
    fn sec7_1_install_through_the_admin_dialog() {
        let f = Facts {
            source: Some(PathBuf::from("/Users/a b/it's \"here\"/caffeinate2-helper")),
            ..facts()
        };
        let p = plan(&prod(), Elevation::AdminDialog, Verb::Install, &f);
        assert_eq!(
            argv(&p),
            [
                "/usr/bin/osascript",
                "-e",
                r#"do shell script "'/Users/a b/it'\\''s \"here\"/caffeinate2-helper' install" with prompt "caffeinate2 wants to install its helper so lid-closed mode can keep your Mac awake with the lid closed." with administrator privileges"#
            ]
        );
        let Plan::Run(c) = p else { unreachable!() };
        assert!(c.quiet && c.dialog && c.banner.is_none());
    }

    // The uninstall dialog has its own prompt, and a line break in the path stays inside the
    // string literal as an escape, never a raw one that ends the script's line.
    #[test]
    fn sec7_1_uninstall_through_the_admin_dialog() {
        let f = Facts {
            source: Some(PathBuf::from("/Users/a\nb/c\rd/caffeinate2-helper")),
            ..facts()
        };
        let p = plan(&prod(), Elevation::AdminDialog, Verb::Uninstall, &f);
        assert_eq!(
            argv(&p),
            [
                "/usr/bin/osascript",
                "-e",
                r#"do shell script "'/Users/a\nb/c\rd/caffeinate2-helper' uninstall" with prompt "caffeinate2 wants to remove its helper." with administrator privileges"#
            ]
        );
        let Plan::Run(c) = p else { unreachable!() };
        assert!(!c.argv[2].to_string_lossy().contains(['\n', '\r']));
    }

    // The DEV instance runs `S install` with no elevation, whatever the other facts say.
    #[test]
    fn sec7_1_dev_runs_unelevated() {
        let dev = Instance::dev(Path::new("/d"));
        let f = Facts {
            current: true,
            tty: false,
            installed: true,
            ..facts()
        };
        for (how, verb, word) in [
            (Elevation::Terminal, Verb::Install, "install"),
            (Elevation::AdminDialog, Verb::Uninstall, "uninstall"),
        ] {
            let p = plan(&dev, how, verb, &f);
            assert_eq!(argv(&p), [S, word]);
            let Plan::Run(c) = p else { unreachable!() };
            assert!(!c.as_root && !c.dialog && c.banner.is_none());
            assert_eq!(c.quiet, how == Elevation::AdminDialog);
        }
    }

    // -128 is `Cancelled`; otherwise the installer's status and last stderr line.
    #[test]
    fn sec11_2_dialog_outcomes() {
        assert_eq!(
            dialog_error("0:226: execution error: User canceled. (-128)\n"),
            (Some(-128), "User canceled.".to_owned())
        );
        assert_eq!(
            dialog_error(
                "0:180: execution error: Removed caffeinate2 0.9 helper (ledger).\rthe old helper did not stop; run: sudo launchctl bootout system/x (1)\n"
            ),
            (
                Some(1),
                "the old helper did not stop; run: sudo launchctl bootout system/x".to_owned()
            )
        );
        assert_eq!(
            dialog_error("something else\n"),
            (None, "something else".to_owned())
        );
        assert_eq!(dialog_error(""), (None, String::new()));

        let dialog = Child {
            argv: Vec::new(),
            banner: None,
            as_root: false,
            quiet: true,
            dialog: true,
        };
        assert_eq!(
            outcome(
                &dialog,
                1,
                "0:226: execution error: User canceled. (-128)\n"
            ),
            Err(InstallError::Cancelled)
        );
        assert_eq!(
            outcome(
                &dialog,
                1,
                "0:9: execution error: could not re-enable sleep (1)\n"
            ),
            Err(InstallError::Failed {
                status: 1,
                message: "could not re-enable sleep".to_owned()
            })
        );
        assert_eq!(outcome(&dialog, 0, ""), Ok(()));
        let terminal = Child {
            dialog: false,
            quiet: false,
            ..dialog
        };
        assert_eq!(
            outcome(&terminal, 64, ""),
            Err(InstallError::Failed {
                status: 64,
                message: String::new()
            })
        );
    }

    // The DEV installer through a real spawn: a stand-in `S` that does what the DEV
    // `caffeinate2-helper install` does (its refusal line, exit 64).
    #[test]
    fn sec7_1_dev_child_status_and_last_line() {
        let dir = std::env::temp_dir().join(format!("c2-setup-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let s = dir.join("caffeinate2-helper");
        std::fs::write(
            &s,
            "#!/bin/sh\necho \"a DEV instance is not installed; run this binary with no arguments\" >&2\nexit 64\n",
        )
        .unwrap();
        std::fs::set_permissions(&s, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        let child = Child {
            argv: vec![s.into_os_string(), OsString::from("install")],
            banner: None,
            as_root: false,
            quiet: true,
            dialog: false,
        };
        assert_eq!(
            execute(&child),
            Err(InstallError::Failed {
                status: 64,
                message: "a DEV instance is not installed; run this binary with no arguments"
                    .to_owned()
            })
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    // The tray's admin-dialog command quoting.
    #[test]
    fn sec7_1_quoting_kept_from_0_9() {
        assert_eq!(
            sh_single_quote("/Users/a b/caffeinate2"),
            "'/Users/a b/caffeinate2'"
        );
        assert_eq!(sh_single_quote("it's"), r"'it'\''s'");
        assert_eq!(applescript_escape(r"'it'\''s'"), r"'it'\\''s'");
        assert_eq!(applescript_escape("say \"hi\""), r#"say \"hi\""#);
        assert_eq!(applescript_escape("a\nb\rc\\n"), r"a\nb\rc\\n");
    }
}
