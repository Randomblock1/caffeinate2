//! `caff status --watch`: re-reads and re-renders on every change until interrupted (SIGINT keeps
//! its default disposition). Everything waits on one kqueue:
//!
//! - notify(3) for power sources and thermal pressure, and powerd's assertion-change
//!   notification, which powerd posts only once asked (`AssertionChanges::register`);
//! - the helper's status pushes (`SubscribeStatus`): holds, pauses, `SleepDisabled`. While the
//!   helper is unreachable the subscription is retried at each safety-net tick;
//! - `EVFILT_VNODE` on the settings file, or on its directory while there is no file;
//! - timers: the safety net (10 s, or a 2 s poll when assertion changes cannot be heard) and a
//!   countdown tick only while a time left is on screen, aligned to the unit it shows.
//!
//! A render that reads as the last one did is not printed (`status::watch::Frames`).

use std::env;
use std::fs::{File, OpenOptions};
use std::io::IsTerminal as _;
use std::os::fd::AsFd as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use caffeinate2_core::context::Context;
use caffeinate2_core::status::human::{self, Style};
use caffeinate2_core::status::watch::{Frames, Mode, POLL, SAFETY_NET, SETTLE, next_tick};
use caffeinate2_core::status::{document, probe};
use caffeinate2_ipc::client::Connection;
use caffeinate2_sys::kqueue::{Events, Filter, Kqueue, vnode};
use caffeinate2_sys::log;
use caffeinate2_sys::notify::{AssertionChanges, Notifications};
use caffeinate2_sys::paths::Instance;

use super::{Args, snapshot_failed};

/// Read-filter tags.
const TAG_POWER: u64 = 1;
const TAG_ASSERTIONS: u64 = 2;
const TAG_CONFIG: u64 = 3;
/// The user event the helper subscription triggers.
const HELPER: usize = 1;
/// Timer idents.
const TIMER_SAFETY: usize = 1;
const TIMER_TICK: usize = 2;
/// How long the subscription waits for the helper's greeting: short, since a retry follows.
const HELPER_GREETING: Duration = Duration::from_secs(2);
/// Events handled before re-reading, however fast they keep coming.
const MAX_SETTLE_ROUNDS: usize = 20;

/// Under a terminal render: how to leave.
const FOOTER: &str = "Watching for changes. Press Ctrl-C to stop.";

/// `caff status --watch`. Returns only on an error: 1.
pub(super) fn run(args: Args, ctx: &Context) -> ExitCode {
    let mut screen = Screen::new(args);
    let kq = match Kqueue::new().and_then(|kq| kq.add_user(HELPER).map(|()| Arc::new(kq))) {
        Ok(kq) => kq,
        Err(e) => return cannot_watch(&e),
    };
    // Each source is optional: without it the safety net still catches its changes.
    let notices = Notifications::register()
        .ok()
        .filter(|n| kq.watch_read(n.fd(), TAG_POWER).is_ok());
    let assertions = AssertionChanges::register()
        .ok()
        .filter(|a| kq.watch_read(a.fd(), TAG_ASSERTIONS).is_ok());
    let safety = if assertions.is_some() {
        SAFETY_NET
    } else {
        POLL
    };
    let mut config = ConfigWatch::new(&ctx.user.config);
    let mut helper: Option<Connection> = None;
    let mut events = Events::with_capacity(16);
    let mut retry = true;
    loop {
        if retry && helper.as_ref().is_none_or(|c| !c.is_open()) {
            helper = subscribe(&ctx.instance, &kq);
        }
        config.arm(&kq);
        let Ok(tick) = screen.show(ctx) else {
            return ExitCode::from(1);
        };
        let armed = kq
            .set_timer(TIMER_SAFETY, Some(safety))
            .and_then(|()| kq.set_timer(TIMER_TICK, tick));
        if let Err(e) = armed.and_then(|()| kq.wait_for_any(&mut events)) {
            return cannot_watch(&e);
        }
        retry = false;
        // A burst (a release posts more than once; a save writes, then renames) is one re-read.
        for _ in 0..MAX_SETTLE_ROUNDS {
            for ev in events.iter() {
                match (ev.filter, ev.udata) {
                    (Filter::Read, TAG_POWER) => {
                        let _ = notices.as_ref().map(Notifications::drain);
                    }
                    (Filter::Read, TAG_ASSERTIONS) => {
                        let _ = assertions.as_ref().map(AssertionChanges::drain);
                    }
                    (Filter::Vnode, TAG_CONFIG) => config.changed(),
                    (Filter::Timer, _) if ev.ident == TIMER_SAFETY => retry = true,
                    _ => {}
                }
            }
            match kq.wait(&mut events, Some(SETTLE)) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
        }
    }
}

fn cannot_watch(e: &std::io::Error) -> ExitCode {
    log::write_stderr(format!("caff: cannot watch for changes: {e}\n").as_bytes());
    ExitCode::from(1)
}

/// Where renders go, and what was last shown there.
struct Screen {
    mode: Mode,
    style: Style,
    verbose: bool,
    footer: String,
    frames: Frames,
    /// The snapshot failure last reported, so it is not repeated at every change.
    last_error: Option<String>,
}

impl Screen {
    fn new(args: Args) -> Screen {
        let mode = if args.json {
            Mode::Json
        } else if std::io::stdout().is_terminal() {
            Mode::Terminal
        } else {
            Mode::Lines
        };
        let style = if mode == Mode::Terminal {
            Style::detect(
                true,
                env::var_os("NO_COLOR").as_deref(),
                env::var_os("TERM").as_deref(),
            )
        } else {
            Style::PLAIN
        };
        Screen {
            mode,
            style,
            verbose: args.verbose,
            footer: format!("\n{}\n", style.dim(FOOTER)),
            frames: Frames::new(mode),
            last_error: None,
        }
    }

    /// Reads the system and prints the render if it reads differently from the last: when the
    /// next countdown tick is due. `Err` when stdout cannot be written.
    fn show(&mut self, ctx: &Context) -> Result<Option<Duration>, ()> {
        let r = match document::report(&probe::read(ctx)) {
            Ok(r) => r,
            Err(code) => {
                // Reported once, then retried at each change until it reads again.
                let message = snapshot_failed(code);
                if self.last_error.as_ref() != Some(&message) {
                    log::write_stderr(message.as_bytes());
                    self.last_error = Some(message);
                }
                return Ok(None);
            }
        };
        self.last_error = None;
        let (key, body) = if self.mode == Mode::Json {
            (document::change_key(&r), document::ndjson(&r))
        } else {
            let text = human::render_styled(&r, self.verbose, ctx.home.as_deref(), self.style);
            (text.clone(), text)
        };
        if let Some(bytes) = self.frames.next(key, &body, &self.footer) {
            log::write_stdout(bytes.as_bytes()).map_err(|_| ())?;
        }
        Ok(next_tick(&r, self.mode))
    }
}

/// A connection subscribed to the helper's status, each push triggering `HELPER` on `kq`; `None`
/// while the helper cannot be reached. The connection reconnects by itself for 30 s after a drop;
/// after that it is closed and replaced at a safety-net tick.
fn subscribe(inst: &Instance, kq: &Arc<Kqueue>) -> Option<Connection> {
    let conn = Connection::open(inst, HELPER_GREETING).ok()?;
    let kq = Arc::clone(kq);
    conn.subscribe(move |_| {
        let _ = kq.trigger_user(HELPER);
    })
    .ok()?;
    Some(conn)
}

/// `EVFILT_VNODE` on the settings file, or on its directory while there is no file (a first save
/// creates it), re-armed after every change: a save replaces the file by renaming another over
/// it, which leaves the watched one deleted.
struct ConfigWatch {
    path: PathBuf,
    /// The watched file or directory, opened `O_EVTONLY`; closing it ends the watch.
    watched: Option<File>,
}

impl ConfigWatch {
    fn new(path: &Path) -> ConfigWatch {
        ConfigWatch {
            path: path.to_owned(),
            watched: None,
        }
    }

    /// Watches the file, or its directory, unless already watching. A directory that does not
    /// exist yet is tried again at the next call.
    fn arm(&mut self, kq: &Kqueue) {
        if self.watched.is_some() {
            return;
        }
        let file = open_evtonly(&self.path)
            .map(|f| (f, false))
            .or_else(|| self.path.parent().and_then(open_evtonly).map(|f| (f, true)));
        let Some((file, dir)) = file else {
            return;
        };
        let changes = if dir {
            vnode::WRITE | vnode::DELETE | vnode::RENAME | vnode::REVOKE
        } else {
            vnode::WRITE
                | vnode::EXTEND
                | vnode::ATTRIB
                | vnode::DELETE
                | vnode::RENAME
                | vnode::REVOKE
        };
        if kq.watch_vnode(file.as_fd(), changes, TAG_CONFIG).is_ok() {
            self.watched = Some(file);
        }
    }

    /// Something changed: watch afresh at the next [`ConfigWatch::arm`], which follows a rename
    /// over the file and a file created in the directory.
    fn changed(&mut self) {
        self.watched = None;
    }
}

/// `path` opened for event notifications only (`O_EVTONLY`: it does not keep a volume from
/// unmounting).
fn open_evtonly(path: &Path) -> Option<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_EVTONLY | libc::O_CLOEXEC)
        .open(path)
        .ok()
}
