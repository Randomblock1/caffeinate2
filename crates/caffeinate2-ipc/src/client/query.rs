//! `status(&Instance)` (one `Status` request, with the greeting), `verdict(&Instance)`, the
//! staleness and compatibility check that never prompts, and `install_source()`, where the helper
//! to install is found.

use std::path::{Path, PathBuf};
use std::time::Duration;

use super::session::{GREETING_TIMEOUT, ReadError, Session, now, read_error, refusal};
use super::types::{ClientError, HelperStatus, Verdict};
use crate::proto::{BUILD_ID, Greeting, Message, Request, Status};
use caffeinate2_sys::paths::Instance;
use caffeinate2_sys::signpost::Span;

/// The status must arrive within 2 s of sending.
const STATUS_TIMEOUT: Duration = Duration::from_secs(2);

/// One status, with the greeting it came after.
///
/// # Errors
/// `NotInstalled`, `NotRunning`, `NotAdmin` (`EACCES` or refusal 7), `Incompatible`, `Timeout`
/// (no greeting in 15 s or no status in 2 s), `Refused` (2 busy, 5 shutting-down, …) or `Io`,
/// including a reply that does not decode.
pub fn status(inst: &Instance) -> Result<HelperStatus, ClientError> {
    let _span = Span::begin(c"helper status");
    let mut s = Session::connect(inst)?;
    let greeting = s.greeting(inst, now() + GREETING_TIMEOUT)?;
    let status = ask_status(&mut s, STATUS_TIMEOUT)?;
    Ok(HelperStatus { greeting, status })
}

/// Sends `Status` and reads the reply by `wait` from now. A write that failed explains a close
/// better than the close does.
fn ask_status(s: &mut Session, wait: Duration) -> Result<Status, ClientError> {
    let sent = s.send(&Request::Status);
    let by = now() + wait;
    match s.read(Some(by)) {
        Ok(Message::Status(status)) => Ok(status),
        Ok(Message::Error { code, message, .. }) => Err(refusal(code, message)),
        Ok(_) => Err(ClientError::Io(
            "the status reply does not decode".to_owned(),
        )),
        Err(e @ (ReadError::Eof | ReadError::Io(_))) => Err(match sent {
            Err(w) => ClientError::Io(w.to_string()),
            Ok(()) => read_error(e),
        }),
        Err(e) => Err(read_error(e)),
    }
}

/// The verdict on the installed helper, without root and without prompting.
#[must_use]
pub fn verdict(inst: &Instance) -> Verdict {
    judge(probe(inst).as_ref(), local_build())
}

/// The build id a helper must greet with to be current: this client's, when an install source
/// exists to replace a stale one with (`None`: not found, so staleness cannot be acted on).
#[must_use]
pub fn local_build() -> Option<&'static str> {
    install_source().map(|_| BUILD_ID)
}

/// Connect and read the greeting, then ask for a status: a non-admin peer is refused right after
/// the greeting.
fn probe(inst: &Instance) -> Result<Greeting, ClientError> {
    let mut s = Session::connect(inst)?;
    probe_on(&mut s, inst, STATUS_TIMEOUT)
}

/// Whether `inst`'s helper is up and healthy: its greeting within `within`, checked to be ours,
/// this `PROTO` and this instance, then its answer to a status request within 2 s. The
/// installer's check that the helper it just bootstrapped runs (I9), and part of P2.
///
/// # Errors
/// As [`status`].
pub fn check(inst: &Instance, within: Duration) -> Result<Greeting, ClientError> {
    let by = now() + within;
    let mut s = connect_by(inst, by)?;
    let greeting = s.greeting(inst, by)?;
    ask_status(&mut s, STATUS_TIMEOUT)?;
    Ok(greeting)
}

/// How long [`connect_by`] waits between tries.
const CONNECT_RETRY: Duration = Duration::from_millis(50);

/// Connects, trying again until `by` while nothing listens yet. `launchctl bootstrap` returns
/// before launchd has made the job's socket (measured: missing right after, present within a
/// second), so a single try right after it fails a good install.
fn connect_by(inst: &Instance, by: caffeinate2_sys::clock::Mono) -> Result<Session, ClientError> {
    loop {
        match Session::connect(inst) {
            Err(ClientError::NotInstalled | ClientError::NotRunning) if now() < by => {
                std::thread::sleep(CONNECT_RETRY);
            }
            other => return other,
        }
    }
}

/// `probe` on a connected session. A greeting is not enough: no status by `wait` (`Timeout`), a
/// refusal (2 busy, 5 shutting-down, …), a close, or another reply is the error that `judge`
/// makes `not-running`, as it does for `caff status`.
fn probe_on(s: &mut Session, inst: &Instance, wait: Duration) -> Result<Greeting, ClientError> {
    let greeting = s.greeting(inst, now() + GREETING_TIMEOUT)?;
    ask_status(s, wait)?;
    Ok(greeting)
}

/// The verdict, from the greeting of one probe (or why there was none) and the build it must
/// have (`None`: no install source, see [`local_build`]). A helper that accepts but does not answer is `NotRunning`. `verdict`
/// judges its own probe; `caff status` judges the greeting of its one STATUS, so a hung helper
/// costs it one timeout. The ids are compared, not hashes of binaries: hashing is for
/// installing and verifying only.
#[must_use]
pub fn judge(probe: Result<&Greeting, &ClientError>, local_build: Option<&str>) -> Verdict {
    match probe {
        Err(ClientError::NotInstalled) => Verdict::NotInstalled,
        Err(ClientError::NotAdmin) => Verdict::NotAdmin,
        Err(ClientError::Incompatible { .. }) => Verdict::Incompatible,
        Err(
            ClientError::NotRunning
            | ClientError::Timeout
            | ClientError::Refused { .. }
            | ClientError::Io(_),
        ) => Verdict::NotRunning,
        Ok(g) => match local_build {
            None => Verdict::Unknown,
            Some(b) if b == g.build => Verdict::Current,
            Some(_) => Verdict::Stale,
        },
    }
}

/// The install source `S`: next to the running executable (cargo, the tarball), or in `../libexec`
/// (the Homebrew formula). `None` when neither is a file.
#[must_use]
pub fn install_source() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?.canonicalize().ok()?;
    source_candidates(&exe).into_iter().find(|p| p.is_file())
}

fn source_candidates(exe: &Path) -> Vec<PathBuf> {
    exe.parent()
        .map(|dir| {
            vec![
                dir.join("caffeinate2-helper"),
                dir.join("../libexec/caffeinate2-helper"),
            ]
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use std::io::Write;
    use std::os::unix::net::UnixStream;
    use std::time::Duration;

    use super::{Session, judge, probe_on, source_candidates};
    use crate::client::{ClientError, Verdict};
    use crate::proto::{Battery, FrameDecoder, Greeting, Message, Refusal, Request, Status, frame};
    use caffeinate2_sys::paths::Instance;
    use caffeinate2_sys::system::ThermalLevel;

    const BUILD: &str = "1.0.0+3f2a9c1e07b40123456789abcdef0123";

    fn greeting() -> Greeting {
        Greeting {
            proto: crate::proto::PROTO,
            version: "1.0.0".to_owned(),
            build: BUILD.to_owned(),
            instance: "prod".to_owned(),
        }
    }

    fn idle() -> Status {
        Status {
            sleep_disabled: Some(false),
            owned: false,
            battery: Battery::Absent,
            draining: false,
            thermal: ThermalLevel::Nominal,
            error: None,
            unsupported: false,
            holds: Vec::new(),
        }
    }

    // Every verdict, case by case.
    #[test]
    fn sec7_6_verdicts() {
        assert_eq!(
            judge(Err(&ClientError::NotInstalled), Some(BUILD)),
            Verdict::NotInstalled
        );
        assert_eq!(
            judge(Err(&ClientError::NotRunning), Some(BUILD)),
            Verdict::NotRunning
        );
        assert_eq!(
            judge(Err(&ClientError::NotAdmin), Some(BUILD)),
            Verdict::NotAdmin
        );
        assert_eq!(
            judge(Err(&ClientError::Incompatible { proto: 9 }), Some(BUILD)),
            Verdict::Incompatible
        );
        assert_eq!(
            judge(Err(&ClientError::Incompatible { proto: 0 }), None),
            Verdict::Incompatible
        );
        assert_eq!(
            judge(Ok(&greeting()), Some(&BUILD.replace('3', "4"))),
            Verdict::Stale
        );
        assert_eq!(judge(Ok(&greeting()), Some(BUILD)), Verdict::Current);
        assert_eq!(judge(Ok(&greeting()), None), Verdict::Unknown);
        assert_eq!(
            judge(Err(&ClientError::Timeout), Some(BUILD)),
            Verdict::NotRunning
        );
        // A greeting, then a refusal or a broken reply (caff status's one status).
        let busy = ClientError::Refused {
            code: 2,
            name: "busy".to_owned(),
        };
        assert_eq!(judge(Err(&busy), Some(BUILD)), Verdict::NotRunning);
        assert_eq!(
            judge(Err(&ClientError::Io("reset".to_owned())), Some(BUILD)),
            Verdict::NotRunning
        );
    }

    /// `probe_on` against a fake helper that greets as DEV, reads the `Status` request, then sends
    /// `answer` and closes (`None`: says nothing more and holds the connection open).
    fn probe_against(answer: Option<Vec<u8>>) -> Result<Greeting, ClientError> {
        let (ours, theirs) = UnixStream::pair().unwrap();
        let mut g = greeting();
        g.instance = "dev".to_owned();
        let server = std::thread::spawn(move || {
            let mut w = theirs.try_clone().unwrap();
            w.write_all(&frame(&Message::Hello(g))).unwrap();
            let mut frames = FrameDecoder::new();
            let mut buf = [0u8; 256];
            let body = loop {
                if let Some(b) = frames.next_frame().unwrap() {
                    break b;
                }
                let n = std::io::Read::read(&mut &theirs, &mut buf).unwrap();
                frames.push(&buf[..n]).unwrap();
            };
            assert_eq!(Request::decode(&body).unwrap(), Request::Status);
            match answer {
                Some(a) => w.write_all(&a).unwrap(),
                // Hold the connection open past the probe's wait.
                None => std::thread::sleep(Duration::from_millis(500)),
            }
        });
        let inst = Instance::dev(std::path::Path::new("/nonexistent"));
        let got = probe_on(&mut Session::new(ours), &inst, Duration::from_millis(100));
        server.join().unwrap();
        got
    }

    // Connected and greeted, but no answer (`Timeout`), a refusal other than 7 (for example 2
    // busy), or an I/O error → not-running; 7 → not-admin; a status → judged by build.
    #[test]
    fn sec7_6_the_probe_after_the_greeting() {
        let refuse = |r: Refusal| Some(frame(&r.message(None)));
        let verdict = |answer| judge(probe_against(answer).as_ref(), Some(BUILD));
        assert!(matches!(
            probe_against(refuse(Refusal::Busy)),
            Err(ClientError::Refused { code: 2, .. })
        ));
        assert_eq!(verdict(refuse(Refusal::Busy)), Verdict::NotRunning);
        assert_eq!(verdict(refuse(Refusal::ShuttingDown)), Verdict::NotRunning);
        assert!(matches!(probe_against(None), Err(ClientError::Timeout)));
        assert_eq!(verdict(None), Verdict::NotRunning);
        assert_eq!(
            verdict(Some(Vec::new())),
            Verdict::NotRunning,
            "closed after the greeting"
        );
        assert_eq!(verdict(Some(b"hello\n".to_vec())), Verdict::NotRunning);
        assert_eq!(
            verdict(Some(frame(&Message::Ok { hold: 1 }))),
            Verdict::NotRunning
        );
        assert_eq!(verdict(refuse(Refusal::Forbidden)), Verdict::NotAdmin);
        assert_eq!(
            verdict(Some(frame(&Message::Status(idle())))),
            Verdict::Current
        );
    }

    // A helper that greets and is gone before the status request is written: the write fails
    // with EPIPE (no SIGPIPE: sessions are `SO_NOSIGPIPE`, and the error is returned), the read
    // sees the close, and the verdict is not-running rather than an abort part way.
    #[test]
    fn sec7_6_a_helper_gone_before_the_request_is_not_running() {
        let (ours, mut theirs) = UnixStream::pair().unwrap();
        caffeinate2_sys::socket::set_nosigpipe(std::os::fd::AsFd::as_fd(&ours)).unwrap();
        let mut g = greeting();
        g.instance = "dev".to_owned();
        theirs
            .write_all(&frame(&Message::Hello(g.clone())))
            .unwrap();
        let inst = Instance::dev(std::path::Path::new("/nonexistent"));
        let mut s = Session::new(ours);
        let by = super::now() + Duration::from_secs(1);
        assert_eq!(s.greeting(&inst, by), Ok(g));
        drop(theirs);
        // The closed peer ends the read at once; a long deadline only keeps a loaded test run
        // from passing it before the first read (a timeout, not the broken pipe).
        let got = super::ask_status(&mut s, Duration::from_secs(10));
        let Err(ClientError::Io(text)) = &got else {
            panic!("expected an I/O error, got {got:?}");
        };
        assert!(text.contains("Broken pipe"), "{text}");
        assert_eq!(
            judge(Err(&ClientError::Io(text.clone())), Some(BUILD)),
            Verdict::NotRunning
        );
    }

    // `launchctl bootstrap` returns before launchd makes the job's socket: `check` keeps trying
    // until its deadline, so a helper whose socket appears 300 ms in still passes (I9), and one
    // that never appears is reported as nothing listening once the deadline passes.
    #[test]
    fn check_waits_for_a_socket_made_after_it_starts() {
        let dir = std::env::temp_dir().join(format!("c2-check-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let inst = Instance::dev(&dir);
        let socket = inst.socket.clone();
        let mut g = greeting();
        g.instance = "dev".to_owned();
        let server = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
            let (theirs, _) = listener.accept().unwrap();
            let mut w = theirs.try_clone().unwrap();
            w.write_all(&frame(&Message::Hello(g))).unwrap();
            let mut frames = FrameDecoder::new();
            let mut buf = [0u8; 256];
            let body = loop {
                if let Some(b) = frames.next_frame().unwrap() {
                    break b;
                }
                let n = std::io::Read::read(&mut &theirs, &mut buf).unwrap();
                frames.push(&buf[..n]).unwrap();
            };
            assert_eq!(Request::decode(&body).unwrap(), Request::Status);
            w.write_all(&frame(&Message::Status(idle()))).unwrap();
        });
        let got = super::check(&inst, Duration::from_secs(5));
        server.join().unwrap();
        assert_eq!(got.map(|g| g.build), Ok(BUILD.to_owned()));

        std::fs::remove_file(&inst.socket).unwrap();
        let started = caffeinate2_sys::clock::monotonic();
        let got = super::check(&inst, Duration::from_millis(200));
        assert!(
            matches!(
                got,
                Err(ClientError::NotInstalled | ClientError::NotRunning)
            ),
            "{got:?}"
        );
        assert!(
            caffeinate2_sys::clock::monotonic().saturating_sub(started)
                >= Duration::from_millis(200)
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    // `<dir>/caffeinate2-helper`, then `<dir>/../libexec/caffeinate2-helper`.
    #[test]
    fn sec7_7_source_candidates() {
        assert_eq!(
            source_candidates(Path::new("/opt/homebrew/Cellar/caffeinate2/1.0.0/bin/caff")),
            [
                PathBuf::from("/opt/homebrew/Cellar/caffeinate2/1.0.0/bin/caffeinate2-helper"),
                PathBuf::from(
                    "/opt/homebrew/Cellar/caffeinate2/1.0.0/bin/../libexec/caffeinate2-helper"
                ),
            ]
        );
    }
}
