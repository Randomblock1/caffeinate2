//! The tray's effect executor outside AppKit: helper holds through `caffeinate2_ipc::client`, local
//! holds through the library, attribution polls, settings reload and writes, the 0.9 migration,
//! the single-instance lock, logging, quitting and the debug-build guards.
//!
//! [`Shell`] owns the reducer's [`Model`] and runs on the main thread, which only runs the reducer
//! and AppKit. Everything that can block runs on one of two serial lanes and comes back as an
//! immutable [`Msg`] through the [`Post`] the AppKit layer supplies, which queues it on the main
//! queue: the worker ([`Backend`]: IOKit snapshots, attribution, local assertions, fsyncing
//! settings and login-item writes) and the helper lane (connects, probes). Polls and probes are
//! single-flight: asked for again while one runs, they run once more after it. What only AppKit can
//! do comes back from [`Shell::handle`] as [`Ui`] actions.
//!
//! Nothing runs on a fixed period. The event [`Hub`] reports signals, power, thermal and
//! assertion notifications, settings-file changes and the one timer, set after every update to
//! [`Shell::next_wake`]; the lid's notification arrives as `Event::Lid`.

use std::collections::{BTreeMap, VecDeque};
use std::ffi::OsString;
use std::fmt;
use std::fs::{self, DirBuilder, File};
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::thread;
use std::time::Duration;

use dispatch2::{DispatchQueue, DispatchRetained};
use libcaff::Kind;

use crate::core::{
    self, Ask, Button, Effect, Event, HoldKey, HoldUpdate, KindSet, Level, LocalError, Model, Now,
    Other, System, View,
};
use caffeinate2_core::attribution::Attribution;
use caffeinate2_core::sessions::Record;
use caffeinate2_core::settings::{self, ConfigEdit};
use caffeinate2_ipc::client::{ClientError, HoldEvent, HoldOptions, InstallError, Verdict};
use jiff::tz::TimeZone;

mod events;
mod live;
mod login;
mod migrate;

#[cfg(test)]
mod tests;

pub use self::events::{Hub, Wake};
pub use self::live::{LiveBackend, LiveHelper, LiveHost};
pub use self::login::{AppStatus, Login, MainApp, NEEDS_APPROVAL};
pub use self::migrate::{LEGACY_PLIST, migrate};

/// How long Quit waits for the worker to release the local assertions before the process exits
/// (which releases them anyway).
const QUIT_FLUSH: Duration = Duration::from_secs(5);

/// The helper side of the shell. `hold`, `update` and `probe` run on the helper lane, `install`
/// on a thread of its own; none runs on the main thread.
pub trait Helper: Send + Sync + 'static {
    /// What keeps a hold alive; dropping it releases the hold.
    type Guard: Send + Sync + 'static;
    /// `Connection::acquire` on the shared connection, opened first if needed: returns without
    /// waiting for the helper. Every event, a first `Refused` included, goes to `on_event`.
    ///
    /// # Errors
    /// The connection could not be opened or is over, which the reducer sees as `OpenFailed`.
    fn hold(
        &self,
        opts: HoldOptions,
        on_event: Box<dyn FnMut(HoldEvent) + Send>,
    ) -> Result<Self::Guard, ClientError>;
    /// `Hold::update`: what the hold asks for, changed in place; the deadline counts from now.
    ///
    /// # Errors
    /// The hold is over; its ending reaches its events.
    fn update(&self, guard: &Self::Guard, opts: HoldOptions) -> Result<(), ClientError>;
    /// `client::status` judged as `client::verdict` judges its probe, with how many holds the
    /// helper has (everyone's) when it answered.
    fn probe(&self) -> (Verdict, Option<usize>);
    /// `caff`'s keep-awakes outside the tray: the helper's status merged with the live session
    /// records (`core::others`). Empty when neither can be read.
    fn others(&self) -> Vec<Other> {
        Vec::new()
    }
    /// [`Helper::others`] now and again on every change of the helper's status, to `on_others`
    /// on another thread, for as long as the returned value is kept. `None` when the helper
    /// cannot be reached. Blocks until the helper greets.
    fn watch_others(&self, _on_others: Box<dyn FnMut(Vec<Other>) + Send>) -> Option<Box<dyn Send>> {
        None
    }
    /// `sessions::stop`: SIGTERM to a detached session and a short wait for its exit.
    ///
    /// # Errors
    /// What stopping it failed with, as text for the log.
    fn stop_session(&self, _record: &Record) -> Result<(), String> {
        Ok(())
    }
    /// `client::uninstall(…, AdminDialog)`.
    ///
    /// # Errors
    /// As `client::uninstall`.
    fn uninstall(&self) -> Result<(), InstallError> {
        Ok(())
    }
    /// `client::install(…, AdminDialog)`, with both outcomes as `Ok`.
    ///
    /// # Errors
    /// As `client::install`.
    fn install(&self) -> Result<(), InstallError>;
}

/// The main-thread side of the shell: clocks, the zone, the log, and the app's own login item,
/// whose `SMAppService` is used on the main thread only.
pub trait Host {
    /// The awake, continuous and wall clocks.
    fn now(&self) -> Now;
    fn log(&mut self, level: Level, message: &str);
    /// The local zone: the menu's times and an ignore's `until` are written in it.
    fn zone(&self) -> TimeZone {
        TimeZone::system()
    }
    /// Whether the user's locale shows times on the 12-hour clock.
    fn clock12(&self) -> bool {
        false
    }
    /// When this tray runs from `caffeinate2.app`: sets the app's own login item (`Some(on)`) or
    /// reads it (`None`), with the result [`Backend::login_item`] gives. `None` for a bare
    /// binary, whose launch agent the worker writes.
    fn app_login(&mut self, _set: Option<bool>) -> Option<(bool, Option<String>)> {
        None
    }
}

/// The worker side of the shell: everything that reads the system or writes to disk. Owned by
/// the worker lane, one call at a time, never on the main thread.
pub trait Backend: Send + 'static {
    /// The system reads of a poll (`full_wake` is the reducer's own).
    fn system(&mut self) -> System;
    /// The attributed holders of this poll's assertion snapshot; `None` when the snapshot could not
    /// be read, so the poll says nothing about programs.
    fn holders(&mut self) -> Option<Vec<(Attribution, Kind)>>;
    /// Make-before-break: the new assertions are acquired before the old ones are released.
    ///
    /// # Errors
    /// The first kind that could not be acquired; the old assertions stay.
    fn set_local(&mut self, want: &KindSet, details: &str) -> Result<KindSet, LocalError>;
    /// The launch agent: writes or removes it (`Some(on)`), or reads it (`None`), first pointing
    /// a broken one (its program gone after an upgrade or a move) at this tray. Whether it is
    /// present afterwards, and the error text if the change failed.
    fn login_item(&mut self, set: Option<bool>) -> (bool, Option<String>);
}

/// What arrives on the main queue.
#[derive(Debug)]
pub enum Msg<G> {
    Event(Event),
    /// An event of the hold opened as `attempt` for `key`.
    Hold {
        key: HoldKey,
        attempt: u64,
        event: HoldEvent,
    },
    /// The return of the `hold()` started as `attempt` for `key`.
    Opened {
        key: HoldKey,
        attempt: u64,
        result: Result<G, ClientError>,
    },
    /// A UI action a worker job ends with.
    Ui(Ui),
    /// What the event hub reported.
    Wake(Vec<Wake>),
}

/// Queues a message for the main thread; called from any thread.
pub type Post<G> = Arc<dyn Fn(Msg<G>) + Send + Sync>;

/// What only the AppKit layer can do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ui {
    ShowCustomPopover(Ask),
    ShowAbout,
    /// Puts the text on the general pasteboard.
    CopyText(String),
    /// Posts a user notification (inside the app bundle only).
    Notify {
        title: String,
        body: String,
    },
    OpenFile(PathBuf),
    OpenUrl(&'static str),
    /// Everything is released: terminate the process.
    Exit,
    /// The app icon with this key was made off the main thread (`appkit::menu::Resolve`).
    AppIcon {
        key: String,
    },
}

/// Where blocking work runs: a serial dispatch queue, or (tests) the calling thread.
pub struct Lane(Option<DispatchRetained<DispatchQueue>>);

impl fmt::Debug for Lane {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(if self.0.is_some() {
            "Lane(queue)"
        } else {
            "Lane(inline)"
        })
    }
}

impl Lane {
    /// A serial dispatch queue: its jobs run one at a time, in order, off the main thread, and it
    /// costs nothing while idle.
    #[must_use]
    pub fn queue(label: &str) -> Lane {
        Lane(Some(DispatchQueue::new(label, None)))
    }

    /// Runs each job at once, on the calling thread: deterministic tests.
    #[must_use]
    pub fn inline() -> Lane {
        Lane(None)
    }

    fn run(&self, job: impl FnOnce() + Send + 'static) {
        match &self.0 {
            Some(queue) => queue.exec_async(job),
            None => job(),
        }
    }

    /// Waits until every job queued so far has run, at most `within`; `false` on a timeout.
    fn flush(&self, within: Duration) -> bool {
        let (tx, rx) = mpsc::sync_channel(1);
        self.run(move || {
            let _ = tx.send(());
        });
        rx.recv_timeout(within).is_ok()
    }
}

/// The two lanes a shell runs its blocking work on.
#[derive(Debug)]
pub struct Lanes {
    pub worker: Lane,
    pub helper: Lane,
}

impl Lanes {
    /// The live lanes: two serial dispatch queues.
    #[must_use]
    pub fn live() -> Lanes {
        Lanes {
            worker: Lane::queue("com.randomblock1.caffeinate2.tray.worker"),
            helper: Lane::queue("com.randomblock1.caffeinate2.tray.helper"),
        }
    }

    /// Both lanes inline (tests).
    #[must_use]
    pub fn inline() -> Lanes {
        Lanes {
            worker: Lane::inline(),
            helper: Lane::inline(),
        }
    }
}

/// One `hold()` in flight or alive for a key.
struct Slot<G> {
    attempt: u64,
    /// `None` until `hold()` returns; shared with an update running on the helper lane.
    guard: Option<Arc<G>>,
    /// Its first event has arrived.
    heard: bool,
    /// A change asked for before `hold()` returned, applied when it does.
    change: Option<HoldOptions>,
}

/// What a change of `config.toml` is noticed by: device, inode, mtime (seconds and nanoseconds) and
/// size of the file the path resolves to.
type Stamp = (u64, u64, i64, i64, u64);

fn stamp(path: &Path) -> Option<Stamp> {
    let m = fs::metadata(path).ok()?;
    Some((m.dev(), m.ino(), m.mtime(), m.mtime_nsec(), m.size()))
}

/// The worker's state: the backend, and the settings file as the tray last read or wrote it.
struct Work<B> {
    backend: B,
    settings: PathBuf,
    stamp: Option<Stamp>,
}

impl<B> Work<B> {
    /// The settings file's new contents, if it changed since the tray last read or wrote it.
    fn reread(&mut self) -> Option<Event> {
        let now = stamp(&self.settings);
        (now != self.stamp).then(|| {
            self.stamp = now;
            Event::ConfigChanged(settings::read(&self.settings))
        })
    }
}

/// A single-flight job: at most one runs; asked for while it runs, it runs once more after.
#[derive(Debug, Default, Clone, Copy)]
struct Flight {
    busy: bool,
    /// Asked for while busy; for a poll, whether with holders.
    again: Option<bool>,
}

/// The tray's state and its effect executor.
pub struct Shell<H: Host, B: Backend, P: Helper> {
    model: Model,
    host: H,
    work: Arc<Mutex<Work<B>>>,
    worker: Lane,
    helper: Arc<P>,
    helper_lane: Lane,
    post: Post<P::Guard>,
    settings: PathBuf,
    /// Every guard of a key, a replaced one included until the new hold's first event.
    guards: BTreeMap<HoldKey, Vec<Slot<P::Guard>>>,
    next_attempt: u64,
    poll: Flight,
    probe: Flight,
    /// Counts `Event::Lid`; `poll_epoch` is its value when the running poll started, so a poll
    /// that read the lid before the latest change does not undo it.
    lid_epoch: u64,
    poll_epoch: u64,
    /// The subscription behind `WatchOthers(true)`.
    watch: Arc<Mutex<Watch>>,
}

/// A `WatchOthers` subscription, opened on a thread of its own. `epoch` counts the effects, so
/// one that opens after the menu has closed (or reopened) is dropped instead of kept.
#[derive(Default)]
struct Watch {
    epoch: u64,
    live: Option<Box<dyn Send>>,
}

impl<H: Host, B: Backend, P: Helper> fmt::Debug for Shell<H, B, P> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Shell")
            .field("model", &self.model)
            .field("settings", &self.settings)
            .field("guards", &self.guards.keys().collect::<Vec<_>>())
            .field("poll", &self.poll)
            .field("probe", &self.probe)
            .finish_non_exhaustive()
    }
}

/// Locks the worker's state; a job that panicked aborted the process, so poison cannot be seen.
fn lock<B>(work: &Mutex<Work<B>>) -> std::sync::MutexGuard<'_, Work<B>> {
    work.lock().unwrap_or_else(PoisonError::into_inner)
}

impl<H: Host, B: Backend, P: Helper> Shell<H, B, P> {
    #[must_use]
    pub fn new(
        host: H,
        backend: B,
        helper: P,
        lanes: Lanes,
        post: Post<P::Guard>,
        settings: PathBuf,
    ) -> Self {
        let work = Work {
            backend,
            settings: settings.clone(),
            stamp: None,
        };
        Shell {
            model: Model::default(),
            host,
            work: Arc::new(Mutex::new(work)),
            worker: lanes.worker,
            helper: Arc::new(helper),
            helper_lane: lanes.helper,
            post,
            settings,
            guards: BTreeMap::new(),
            next_attempt: 0,
            poll: Flight::default(),
            probe: Flight::default(),
            lid_epoch: 0,
            poll_epoch: 0,
            watch: Arc::default(),
        }
    }

    /// `Started`: after the migration, with the file as it is now (one small read on the main
    /// thread, before anything shows); the first poll follows on the worker.
    pub fn start(&mut self, login_item: bool, show_login_item: bool) -> Vec<Ui> {
        let config = {
            let mut work = lock(&self.work);
            work.stamp = stamp(&self.settings);
            settings::read(&self.settings)
        };
        let mut ui = self.event(Event::Started {
            config,
            login_item,
            show_login_item,
            sys: System::default(),
            settings_path: self.settings.clone(),
            zone: self.host.zone(),
            clock12: self.host.clock12(),
        });
        let holders = self.model.config.watch.enabled;
        ui.extend(self.run_effects(vec![Effect::Poll { holders }]));
        ui
    }

    pub fn handle(&mut self, msg: Msg<P::Guard>) -> Vec<Ui> {
        match msg {
            Msg::Event(mut e) => {
                let follow = match &mut e {
                    Event::Polled { sys, .. } => {
                        if self.poll_epoch != self.lid_epoch {
                            sys.lid_closed = self.model.sys.lid_closed;
                            sys.clamshell_causes_sleep = self.model.sys.clamshell_causes_sleep;
                        }
                        self.landed_poll()
                    }
                    Event::HelperProbed(_) => self.landed_probe(),
                    Event::Lid { .. } => {
                        self.lid_epoch += 1;
                        None
                    }
                    _ => None,
                };
                let mut ui = self.event(e);
                if let Some(effect) = follow {
                    ui.extend(self.run_effects(vec![effect]));
                }
                ui
            }
            Msg::Hold {
                key,
                attempt,
                event,
            } => {
                // A closed guard's events can still be queued: only a live slot's count.
                let Some(slots) = self.guards.get_mut(&key) else {
                    return Vec::new();
                };
                let newest = slots.iter().map(|s| s.attempt).max();
                let Some(slot) = slots.iter_mut().find(|s| s.attempt == attempt) else {
                    return Vec::new();
                };
                if !slot.heard {
                    slot.heard = true;
                    // The replaced guards live until the new hold's first event.
                    if newest == Some(attempt) {
                        slots.retain(|s| s.attempt >= attempt);
                    }
                }
                self.event(Event::Hold(key, HoldUpdate::Event(event)))
            }
            Msg::Opened {
                key,
                attempt,
                result,
            } => {
                let slots = self.guards.get_mut(&key);
                let slot = slots.and_then(|s| s.iter_mut().find(|s| s.attempt == attempt));
                match (slot, result) {
                    (Some(slot), Ok(guard)) => {
                        let guard = Arc::new(guard);
                        slot.guard = Some(Arc::clone(&guard));
                        if let Some(opts) = slot.change.take() {
                            self.change(guard, opts);
                        }
                        Vec::new()
                    }
                    (Some(_), Err(e)) => {
                        self.drop_slot(&key, attempt);
                        self.event(Event::Hold(key, HoldUpdate::OpenFailed(e)))
                    }
                    // Closed while it opened: dropping the guard releases it.
                    (None, _) => Vec::new(),
                }
            }
            Msg::Ui(ui) => vec![ui],
            Msg::Wake(wakes) => self.wake(&wakes),
        }
    }

    /// The hub's wakes: Quit, a re-read of the settings file if it changed (the tray's own writes
    /// left its stamp, so they read as no change), a poll for system changes, and the timer's
    /// `Event::Tick`.
    fn wake(&mut self, wakes: &[Wake]) -> Vec<Ui> {
        let mut ui = Vec::new();
        if wakes.contains(&Wake::Quit) {
            return self.event(Event::Quit);
        }
        if wakes.contains(&Wake::Settings) {
            self.on_worker(|w| w.reread().map(Msg::Event));
        }
        if wakes.contains(&Wake::Timer) {
            ui.extend(self.event(Event::Tick));
        } else if wakes
            .iter()
            .any(|w| matches!(w, Wake::Power | Wake::Thermal | Wake::Assertions))
        {
            let assertions = wakes.contains(&Wake::Assertions);
            ui.extend(self.event(Event::Changed { assertions }));
        }
        ui
    }

    /// How long until the reducer next needs an `Event::Tick` ([`core::next_wake`]).
    #[must_use]
    pub fn next_wake(&self) -> Option<Duration> {
        core::next_wake(&self.model, self.host.now())
    }

    /// The status item alone, for updates while the menu is closed.
    #[must_use]
    pub fn button(&self) -> Button {
        core::button(&self.model, self.host.now())
    }

    #[must_use]
    pub fn view(&self) -> View {
        core::view(&self.model, self.host.now())
    }

    #[must_use]
    pub fn model(&self) -> &Model {
        &self.model
    }

    #[must_use]
    pub fn now(&self) -> Now {
        self.host.now()
    }

    /// The keys with at least one guard alive or opening.
    #[must_use]
    pub fn guarded(&self) -> Vec<HoldKey> {
        self.guards.keys().cloned().collect()
    }

    /// Waits for the worker to finish what is queued on it, at most `within` (tests, and Quit).
    pub fn flush(&self, within: Duration) -> bool {
        self.worker.flush(within)
    }

    fn drop_slot(&mut self, key: &HoldKey, attempt: u64) {
        if let Some(slots) = self.guards.get_mut(key) {
            slots.retain(|s| s.attempt != attempt);
            if slots.is_empty() {
                self.guards.remove(key);
            }
        }
    }

    /// A poll's result is in: the poll asked for while it ran, if any.
    fn landed_poll(&mut self) -> Option<Effect> {
        let again = self.poll.again.take();
        self.poll.busy = false;
        again.map(|holders| Effect::Poll { holders })
    }

    /// A probe's verdict is in: the probe asked for while it ran, if any.
    fn landed_probe(&mut self) -> Option<Effect> {
        let again = self.probe.again.take();
        self.probe.busy = false;
        again.map(|_| Effect::ProbeHelper)
    }

    /// Runs the reducer on `first` and on every event its effects produce at once, in order.
    fn event(&mut self, first: Event) -> Vec<Ui> {
        let mut ui = Vec::new();
        let mut queue = VecDeque::from([first]);
        while let Some(e) = queue.pop_front() {
            let now = self.host.now();
            for effect in core::update(&mut self.model, e, now) {
                self.execute(effect, &mut queue, &mut ui);
            }
        }
        ui
    }

    /// Executes effects that did not come from the reducer (a follow-up poll or probe).
    fn run_effects(&mut self, effects: Vec<Effect>) -> Vec<Ui> {
        let mut ui = Vec::new();
        let mut queue = VecDeque::new();
        for effect in effects {
            self.execute(effect, &mut queue, &mut ui);
        }
        while let Some(e) = queue.pop_front() {
            ui.extend(self.event(e));
        }
        ui
    }

    /// Runs `job` on the worker with its state; what it returns is posted to the main queue.
    fn on_worker(&self, job: impl FnOnce(&mut Work<B>) -> Option<Msg<P::Guard>> + Send + 'static) {
        let work = Arc::clone(&self.work);
        let post = Arc::clone(&self.post);
        self.worker.run(move || {
            let msg = job(&mut lock(&work));
            if let Some(msg) = msg {
                post(msg);
            }
        });
    }

    fn execute(&mut self, effect: Effect, queue: &mut VecDeque<Event>, ui: &mut Vec<Ui>) {
        match effect {
            Effect::Poll { holders } => self.poll(holders),
            Effect::SetLocal { want, details } => self.on_worker(move |w| {
                let result = w.backend.set_local(&want, &details);
                Some(Msg::Event(Event::LocalDone(result)))
            }),
            Effect::HoldOpen { key, opts } => self.open(key, opts),
            Effect::HoldChange { key, opts } => {
                // The newest guard is the hold the model knows.
                let slot = self
                    .guards
                    .get_mut(&key)
                    .and_then(|slots| slots.iter_mut().max_by_key(|s| s.attempt));
                match slot {
                    Some(Slot {
                        guard: Some(guard), ..
                    }) => {
                        let guard = Arc::clone(guard);
                        self.change(guard, opts);
                    }
                    Some(slot) => slot.change = Some(opts),
                    None => {}
                }
            }
            Effect::HoldClose { key } => {
                // Dropping the guards is the release, and cannot fail.
                self.guards.remove(&key);
            }
            Effect::ProbeHelper => self.probe(),
            Effect::ReadOthers => self.read_others(None),
            Effect::StopSession(record) => self.read_others(Some(record)),
            Effect::WatchOthers(on) => self.watch_others(on),
            Effect::RunInstall => {
                let helper = Arc::clone(&self.helper);
                let post = Arc::clone(&self.post);
                let spawned = spawn("caffeinate2-tray-install", move || {
                    post(Msg::Event(Event::InstallDone(helper.install())));
                });
                if let Err(e) = spawned {
                    let e = InstallError::Client(ClientError::Io(e.to_string()));
                    queue.push_back(Event::InstallDone(Err(e)));
                }
            }
            Effect::RunUninstall => {
                let helper = Arc::clone(&self.helper);
                let post = Arc::clone(&self.post);
                let spawned = spawn("caffeinate2-tray-uninstall", move || {
                    post(Msg::Event(Event::UninstallDone(helper.uninstall())));
                });
                if let Err(e) = spawned {
                    let e = InstallError::Client(ClientError::Io(e.to_string()));
                    queue.push_back(Event::UninstallDone(Err(e)));
                }
            }
            Effect::CopyText(text) => ui.push(Ui::CopyText(text)),
            Effect::Notify { title, body } => ui.push(Ui::Notify { title, body }),
            Effect::SaveConfig(edit) => self.save(edit),
            Effect::ReadLoginItem => {
                if let Some((present, _)) = self.host.app_login(None) {
                    queue.push_back(Event::LoginItemRead { present });
                } else {
                    self.on_worker(|w| {
                        let (present, _) = w.backend.login_item(None);
                        Some(Msg::Event(Event::LoginItemRead { present }))
                    });
                }
            }
            Effect::WriteLoginItem(on) => {
                if let Some((present, error)) = self.host.app_login(Some(on)) {
                    queue.push_back(Event::LoginItemDone { present, error });
                } else {
                    self.on_worker(move |w| {
                        let (present, error) = w.backend.login_item(Some(on));
                        Some(Msg::Event(Event::LoginItemDone { present, error }))
                    });
                }
            }
            Effect::ShowCustomPopover(ask) => ui.push(Ui::ShowCustomPopover(ask)),
            Effect::ShowAbout => ui.push(Ui::ShowAbout),
            Effect::OpenFile(path) => self.open_file(path),
            Effect::OpenUrl(url) => ui.push(Ui::OpenUrl(url)),
            Effect::Log(level, message) => self.host.log(level, &message),
            Effect::Exit => {
                // The local assertions are released on the worker (`SetLocal` before `Exit`).
                if !self.worker.flush(QUIT_FLUSH) {
                    self.host
                        .log(Level::Warn, "quit: the worker did not finish in time");
                }
                ui.push(Ui::Exit);
            }
        }
    }

    /// `Poll`, single-flight: the system reads, the holders if asked, and a re-read of a settings
    /// file that changed.
    fn poll(&mut self, holders: bool) {
        if self.poll.busy {
            self.poll.again = Some(self.poll.again.unwrap_or(false) || holders);
            return;
        }
        self.poll.busy = true;
        self.poll_epoch = self.lid_epoch;
        let post = Arc::clone(&self.post);
        self.on_worker(move |w| {
            let _span = caffeinate2_sys::signpost::Span::begin(c"tray poll");
            if let Some(changed) = w.reread() {
                post(Msg::Event(changed));
            }
            let sys = w.backend.system();
            let holders = if holders { w.backend.holders() } else { None };
            Some(Msg::Event(Event::Polled { sys, holders }))
        });
    }

    /// `ReadOthers` on the helper lane, after stopping `stop`'s session if given.
    fn read_others(&self, stop: Option<Record>) {
        let helper = Arc::clone(&self.helper);
        let post = Arc::clone(&self.post);
        self.helper_lane.run(move || {
            if let Some(record) = stop
                && let Err(e) = helper.stop_session(&record)
            {
                let line = format!("caff session {} (pid {}): {e}", record.id, record.pid);
                crate::logging::log(Level::Warn, &line);
            }
            post(Msg::Event(Event::Others(helper.others())));
        });
    }

    /// `WatchOthers`: ends the current subscription, and for `true` opens a new one on a thread
    /// of its own (the greeting may wait for the helper, which must not hold up the helper lane).
    fn watch_others(&mut self, on: bool) {
        let old = {
            let mut w = self.watch.lock().unwrap_or_else(PoisonError::into_inner);
            w.epoch += 1;
            w.live.take()
        };
        drop(old);
        if !on {
            return;
        }
        let (helper, post, slot) = (
            Arc::clone(&self.helper),
            Arc::clone(&self.post),
            Arc::clone(&self.watch),
        );
        let epoch = slot.lock().unwrap_or_else(PoisonError::into_inner).epoch;
        let spawned = spawn("caffeinate2-tray-others", move || {
            let Some(live) =
                helper.watch_others(Box::new(move |o| post(Msg::Event(Event::Others(o)))))
            else {
                return;
            };
            let mut w = slot.lock().unwrap_or_else(PoisonError::into_inner);
            if w.epoch == epoch {
                w.live = Some(live);
            } else {
                drop(w);
                drop(live);
            }
        });
        if let Err(e) = spawned {
            let line = format!("Also Keeping Awake will not refresh: {e}");
            self.host.log(Level::Warn, &line);
        }
    }

    /// `ProbeHelper`, single-flight on the helper lane, so a slow probe never piles up threads.
    fn probe(&mut self) {
        if self.probe.busy {
            self.probe.again = Some(false);
            return;
        }
        self.probe.busy = true;
        let helper = Arc::clone(&self.helper);
        let post = Arc::clone(&self.post);
        self.helper_lane.run(move || {
            let (verdict, holds) = helper.probe();
            post(Msg::Event(Event::HelperHolds(holds)));
            post(Msg::Event(Event::HelperProbed(verdict)));
        });
    }

    /// `SaveConfig` on the worker; the new stamp is the tray's own, so its write is not read back
    /// as a change.
    fn save(&mut self, edit: ConfigEdit) {
        let now = self.host.now().wall.unix_secs();
        let zone = self.host.zone();
        self.on_worker(move |w| {
            let result = settings::save(&w.settings, &[edit], now, &zone);
            w.stamp = stamp(&w.settings);
            Some(Msg::Event(Event::SaveDone(result)))
        });
    }

    /// Open Settings File. A missing file is first created from the template, so there is
    /// something to open; while writes are blocked nothing is written.
    fn open_file(&mut self, path: PathBuf) {
        let blocked = self.model.writes_blocked;
        let now = self.host.now().wall.unix_secs();
        let zone = self.host.zone();
        self.on_worker(move |w| {
            if !path.exists() && !blocked {
                if let Err(e) = settings::save(&path, &[], now, &zone) {
                    crate::logging::log(Level::Error, &format!("settings file: {e}"));
                }
                if path == w.settings {
                    w.stamp = stamp(&w.settings);
                }
            }
            Some(Msg::Ui(Ui::OpenFile(path)))
        });
    }

    /// `HoldChange` on the helper lane. A failure means the hold is over, which its own events
    /// report.
    fn change(&self, guard: Arc<P::Guard>, opts: HoldOptions) {
        let helper = Arc::clone(&self.helper);
        self.helper_lane.run(move || {
            if let Err(e) = helper.update(&guard, opts) {
                crate::logging::log(Level::Warn, &format!("hold change: {e}"));
            }
        });
    }

    /// `HoldOpen`: `hold()` on the helper lane, whose events and return come back tagged with
    /// `attempt`.
    fn open(&mut self, key: HoldKey, opts: HoldOptions) {
        let attempt = self.next_attempt;
        self.next_attempt += 1;
        let helper = Arc::clone(&self.helper);
        let post = Arc::clone(&self.post);
        let k = key.clone();
        self.guards.entry(key).or_default().push(Slot {
            attempt,
            guard: None,
            heard: false,
            change: None,
        });
        self.helper_lane.run(move || {
            let events = Arc::clone(&post);
            let event_key = k.clone();
            let on_event = Box::new(move |event| {
                events(Msg::Hold {
                    key: event_key.clone(),
                    attempt,
                    event,
                });
            });
            let result = helper.hold(opts, on_event);
            post(Msg::Opened {
                key: k,
                attempt,
                result,
            });
        });
    }
}

fn spawn(name: &str, f: impl FnOnce() + Send + 'static) -> io::Result<()> {
    thread::Builder::new()
        .name(name.to_owned())
        .spawn(f)
        .map(drop)
}

// ───────────────────────────── the process ─────────────────────────────

/// The usage line for a bad argument.
pub const USAGE: &str = "usage: caffeinate2-tray [--instance-dir DIR] [--version | --help]\n";
pub const HELP: &str = "caffeinate2-tray: the caffeinate2 menu bar app. It runs in place and \
keeps the terminal it was started from.\n\nusage: caffeinate2-tray [--instance-dir DIR] \
[--version | --help]\n\n  --instance-dir DIR  use the development instance in DIR (also \
CAFF_INSTANCE_DIR)\n";
pub const ALREADY_RUNNING: &str = "caffeinate2-tray is already running\n";
/// Below macOS 15.
pub const NEEDS_MACOS_15: &str = "caffeinate2-tray: needs macOS 15 or later\n";

/// What the command line asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Args {
    /// Run, in the DEV instance of `--instance-dir` when given.
    Run(Option<OsString>),
    Version,
    Help,
    /// Exit 2 with [`USAGE`].
    Bad,
}

/// Parses the arguments after `argv[0]`.
#[must_use]
pub fn parse_args(args: &[OsString]) -> Args {
    let mut args = args.to_vec();
    let Ok(dir) = caffeinate2_sys::paths::take_instance_dir(&mut args) else {
        return Args::Bad;
    };
    match args.as_slice() {
        [] => Args::Run(dir),
        [a] if a == "--version" => Args::Version,
        [a] if a == "--help" => Args::Help,
        _ => Args::Bad,
    }
}

/// `caffeinate2-tray <semver>`.
#[must_use]
pub fn version_line() -> String {
    format!("caffeinate2-tray {}\n", env!("CARGO_PKG_VERSION"))
}

/// The macOS 15 check: an unreadable version runs.
#[must_use]
pub fn macos_supported(major: Option<u32>) -> bool {
    major.is_none_or(|m| m >= 15)
}

/// The debug-build guard: another `caffeinate2-tray` of this user than `own`.
#[must_use]
pub fn other_tray(own: i32, trays: &[i32]) -> Option<i32> {
    trays.iter().copied().find(|&pid| pid != own)
}

/// DEV's refusal while another tray runs.
#[must_use]
pub fn other_tray_message(pid: i32) -> String {
    format!("another caffeinate2-tray is running (pid {pid}); quit it first\n")
}

/// The single-instance lock, creating its directory 0755 when missing, with this process's pid
/// written in it (`<pid>\n`) for `caff status`. `Ok(None)` when another tray holds it.
///
/// # Errors
/// Creating the directory, opening the lock file or writing the pid failed.
pub fn single_instance(lock: &Path) -> io::Result<Option<File>> {
    if let Some(dir) = lock.parent().filter(|d| !d.exists()) {
        DirBuilder::new().recursive(true).mode(0o755).create(dir)?;
    }
    let Some(file) = caffeinate2_sys::fs::lock_exclusive(lock)? else {
        return Ok(None);
    };
    caffeinate2_sys::fs::record_holder(&file)?;
    Ok(Some(file))
}
