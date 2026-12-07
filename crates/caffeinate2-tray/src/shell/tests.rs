//! The shell's guard bookkeeping and process rules, with a fake host and a fake helper whose
//! holds the test drives by hand.

use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use libcaff::Kind;

use super::{
    Args, Backend, Helper, Host, Hub, Lanes, Msg, Shell, Ui, Wake, macos_supported, other_tray,
    parse_args,
};
use crate::core::{
    Cmd, Event, HoldKey, HoldState, IgnoreFor, KindSet, Level, LocalError, Now, Other, System,
    Timestamp,
};
use caffeinate2_core::attribution::{Attribution, ProgramKey};
use caffeinate2_core::settings::Opt;
use caffeinate2_ipc::client::{ClientError, HoldEvent, HoldOptions, InstallError, Verdict};

/// A guard that records its release.
#[derive(Debug)]
struct Guard(u64, Arc<Mutex<Vec<u64>>>);

impl Drop for Guard {
    fn drop(&mut self) {
        self.1.lock().expect("lock").push(self.0);
    }
}

/// `hold()` returns at once with a numbered guard; the test sends the events itself.
struct FakeHelper {
    opened: Arc<Mutex<u64>>,
    /// Each `update`: the guard's number and the new options.
    changed: Arc<Mutex<Vec<(u64, HoldOptions)>>>,
    released: Arc<Mutex<Vec<u64>>>,
    probes: Arc<Mutex<u32>>,
    /// Each `watch_others`: its callback, and a sender whose drop (the subscription's) ends it.
    watches: Mutex<Sender<Watched>>,
}

type Watched = (Box<dyn FnMut(Vec<Other>) + Send>, Receiver<()>);

/// Sends `()` when dropped.
struct Ends(Sender<()>);

impl Drop for Ends {
    fn drop(&mut self) {
        let _ = self.0.send(());
    }
}

impl Helper for FakeHelper {
    type Guard = Guard;
    fn hold(
        &self,
        _opts: HoldOptions,
        _on_event: Box<dyn FnMut(HoldEvent) + Send>,
    ) -> Result<Guard, ClientError> {
        let mut n = self.opened.lock().expect("lock");
        *n += 1;
        Ok(Guard(*n, Arc::clone(&self.released)))
    }
    fn update(&self, guard: &Guard, opts: HoldOptions) -> Result<(), ClientError> {
        self.changed.lock().expect("lock").push((guard.0, opts));
        Ok(())
    }
    fn probe(&self) -> (Verdict, Option<usize>) {
        *self.probes.lock().expect("lock") += 1;
        (Verdict::Current, Some(0))
    }
    fn install(&self) -> Result<(), InstallError> {
        Ok(())
    }
    fn watch_others(&self, on_others: Box<dyn FnMut(Vec<Other>) + Send>) -> Option<Box<dyn Send>> {
        let (tx, ended) = channel();
        let _ = self.watches.lock().expect("lock").send((on_others, ended));
        Some(Box::new(Ends(tx)))
    }
}

struct FakeHost {
    now: Arc<Mutex<Now>>,
}

impl Host for FakeHost {
    fn now(&self) -> Now {
        *self.now.lock().expect("lock")
    }
    fn log(&mut self, _level: Level, _message: &str) {}
    fn zone(&self) -> jiff::tz::TimeZone {
        jiff::tz::TimeZone::fixed(jiff::tz::Offset::from_seconds(CST).expect("offset"))
    }
}

struct FakeBackend {
    local: Arc<Mutex<Vec<KindSet>>>,
    polls: Arc<Mutex<u32>>,
}

impl Backend for FakeBackend {
    /// An open lid, every time.
    fn system(&mut self) -> System {
        *self.polls.lock().expect("lock") += 1;
        System::default()
    }
    fn holders(&mut self) -> Option<Vec<(Attribution, Kind)>> {
        Some(Vec::new())
    }
    fn set_local(&mut self, want: &KindSet, _details: &str) -> Result<KindSet, LocalError> {
        self.local.lock().expect("lock").push(want.clone());
        Ok(want.clone())
    }
    fn login_item(&mut self, set: Option<bool>) -> (bool, Option<String>) {
        (set.unwrap_or(false), None)
    }
}

/// The fake host's zone: −06:00 all year.
const CST: i32 = -6 * 3600;

struct Rig {
    shell: Shell<FakeHost, FakeBackend, FakeHelper>,
    inbox: Receiver<Msg<Guard>>,
    released: Arc<Mutex<Vec<u64>>>,
    local: Arc<Mutex<Vec<KindSet>>>,
    now: Arc<Mutex<Now>>,
    dir: PathBuf,
    polls: Arc<Mutex<u32>>,
    probes: Arc<Mutex<u32>>,
    changed: Arc<Mutex<Vec<(u64, HoldOptions)>>>,
    watches: Receiver<Watched>,
}

impl Rig {
    fn new(tag: &str) -> Rig {
        let dir = std::env::temp_dir().join(format!("c2-shell-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        let (tx, inbox) = channel();
        let tx = Mutex::new(tx);
        let post = Arc::new(move |m| {
            let _ = tx.lock().expect("lock").send(m);
        });
        let released = Arc::new(Mutex::new(Vec::new()));
        let local = Arc::new(Mutex::new(Vec::new()));
        let now = Arc::new(Mutex::new(Now {
            awake: Duration::from_secs(1000),
            cont: Duration::from_secs(1000),
            wall: Timestamp::from_unix_secs(1_800_000_000),
        }));
        let host = FakeHost {
            now: Arc::clone(&now),
        };
        let polls = Arc::new(Mutex::new(0));
        let probes = Arc::new(Mutex::new(0));
        let backend = FakeBackend {
            local: Arc::clone(&local),
            polls: Arc::clone(&polls),
        };
        let changed = Arc::new(Mutex::new(Vec::new()));
        let (watch_tx, watches) = channel();
        let helper = FakeHelper {
            watches: Mutex::new(watch_tx),
            opened: Arc::new(Mutex::new(0)),
            changed: Arc::clone(&changed),
            released: Arc::clone(&released),
            probes: Arc::clone(&probes),
        };
        let lanes = Lanes::inline();
        let shell = Shell::new(host, backend, helper, lanes, post, dir.join("config.toml"));
        Rig {
            shell,
            inbox,
            released,
            local,
            now,
            dir,
            polls,
            probes,
            changed,
            watches,
        }
    }

    fn count(n: &Arc<Mutex<u32>>) -> u32 {
        *n.lock().expect("lock")
    }

    fn next(&self) -> Msg<Guard> {
        self.inbox
            .recv_timeout(Duration::from_secs(5))
            .expect("a message")
    }

    /// Delivers messages until one matches, handling each.
    fn until(&mut self, mut want: impl FnMut(&Msg<Guard>) -> bool) {
        loop {
            let m = self.next();
            let done = want(&m);
            self.shell.handle(m);
            if done {
                return;
            }
        }
    }

    fn cmd(&mut self, c: Cmd) {
        self.shell.handle(Msg::Event(Event::Command(c)));
    }

    fn released(&self) -> Vec<u64> {
        self.released.lock().expect("lock").clone()
    }
}

fn opened(m: &Msg<Guard>) -> Option<(HoldKey, u64)> {
    match m {
        Msg::Opened { key, attempt, .. } => Some((key.clone(), *attempt)),
        _ => None,
    }
}

/// A session with lid-closed ticked and a usable helper, its hold opened and Active.
fn active_session(rig: &mut Rig) -> u64 {
    rig.shell.start(false, true);
    rig.until(|m| matches!(m, Msg::Event(Event::HelperProbed(_))));
    rig.cmd(Cmd::SetOption(Opt::LidClosed, true));
    rig.cmd(Cmd::StartFor(None));
    let mut attempt = 0;
    rig.until(|m| {
        opened(m).is_some_and(|(_, g)| {
            attempt = g;
            true
        })
    });
    rig.shell.handle(Msg::Hold {
        key: HoldKey::Session,
        attempt,
        event: HoldEvent::Active,
    });
    attempt
}

// A new time or new limits change the working hold in place: no second hold that the helper might
// refuse, and nothing is released.
#[test]
fn t2_3_a_new_time_changes_the_hold_in_place() {
    let mut rig = Rig::new("change");
    let first = active_session(&mut rig);
    rig.cmd(Cmd::ChangeTime(Some(Duration::from_hours(1))));
    while let Ok(m) = rig.inbox.try_recv() {
        assert!(opened(&m).is_none(), "no second hold");
        rig.shell.handle(m);
    }
    let changed = rig.changed.lock().expect("lock").clone();
    assert_eq!(changed.len(), 1);
    assert_eq!(changed[0].0, first + 1, "the guard of the first open");
    assert_eq!(changed[0].1.deadline, Some(Duration::from_hours(1)));
    assert_eq!(rig.released(), Vec::<u64>::new());
    assert_eq!(
        rig.shell.model().holds[&HoldKey::Session].state,
        HoldState::Active
    );
    rig.cmd(Cmd::Stop);
    assert_eq!(rig.released(), [1]);
    assert_eq!(rig.shell.guarded(), Vec::<HoldKey>::new());
}

// A change asked for before `hold()` returned is applied once the guard arrives.
#[test]
fn t2_3_a_change_before_the_guard_waits_for_it() {
    let mut rig = Rig::new("change-early");
    rig.shell.start(false, true);
    rig.until(|m| matches!(m, Msg::Event(Event::HelperProbed(_))));
    rig.cmd(Cmd::SetOption(Opt::LidClosed, true));
    rig.cmd(Cmd::StartFor(None));
    // `hold()` ran inline; its return waits in the inbox.
    rig.cmd(Cmd::ChangeTime(Some(Duration::from_hours(2))));
    assert!(rig.changed.lock().expect("lock").is_empty());
    rig.until(|m| opened(m).is_some());
    let changed = rig.changed.lock().expect("lock").clone();
    assert_eq!(changed.len(), 1);
    assert_eq!(changed[0].1.deadline, Some(Duration::from_hours(2)));
}
// An ending closes the key's guard with its record, so no guard outlives it.
#[test]
fn t2_3_an_ending_drops_the_guard_of_the_key() {
    let mut rig = Rig::new("ending");
    let first = active_session(&mut rig);
    rig.shell.handle(Msg::Hold {
        key: HoldKey::Session,
        attempt: first,
        event: HoldEvent::Ended(caffeinate2_ipc::client::EndReason::Override),
    });
    assert_eq!(rig.released(), [1]);
    assert_eq!(rig.shell.guarded(), Vec::<HoldKey>::new());
    assert!(!rig.shell.model().holds.contains_key(&HoldKey::Session));
}

// A guard whose key closed while `hold()` ran is released when it arrives.
#[test]
fn t2_3_a_guard_that_arrives_after_its_close_is_released() {
    let mut rig = Rig::new("late");
    rig.shell.start(false, true);
    rig.until(|m| matches!(m, Msg::Event(Event::HelperProbed(_))));
    rig.cmd(Cmd::SetOption(Opt::LidClosed, true));
    rig.cmd(Cmd::StartFor(None));
    // The worker's results (the save, the local assertions) arrive too; `Opened` is held back.
    let m = loop {
        let m = rig.next();
        if opened(&m).is_some() {
            break m;
        }
        rig.shell.handle(m);
    };
    rig.cmd(Cmd::Stop);
    rig.shell.handle(m);
    assert_eq!(rig.released(), [1]);
    assert_eq!(rig.shell.guarded(), Vec::<HoldKey>::new());
}

// While the menu is open a subscription feeds Also Keeping Awake; closing the menu drops it, and
// one that opens after a reopen replaced it is dropped rather than kept.
#[test]
fn the_open_menu_watches_the_others() {
    let mut rig = Rig::new("watch");
    rig.shell.start(false, true);
    rig.shell.handle(Msg::Event(Event::MenuOpened));
    let (mut on_others, ended) = rig
        .watches
        .recv_timeout(Duration::from_secs(5))
        .expect("a subscription");
    let other = Other {
        name: "make".to_owned(),
        pid: 42,
        ends: None,
        lid_closed: true,
        session: None,
    };
    on_others(vec![other.clone()]);
    rig.until(|m| matches!(m, Msg::Event(Event::Others(o)) if *o == [other.clone()]));
    rig.shell.handle(Msg::Event(Event::MenuClosed));
    ended
        .recv_timeout(Duration::from_secs(5))
        .expect("closing the menu ends it");

    rig.shell.handle(Msg::Event(Event::MenuOpened));
    rig.shell.handle(Msg::Event(Event::MenuClosed));
    rig.shell.handle(Msg::Event(Event::MenuOpened));
    // Both open on threads of their own, in either order: the first opening's is stale.
    let ends: Vec<Receiver<()>> = (0..2)
        .map(|_| {
            rig.watches
                .recv_timeout(Duration::from_secs(5))
                .expect("a subscription per opening")
                .1
        })
        .collect();
    let stale = ends
        .iter()
        .filter(|e| e.recv_timeout(Duration::from_secs(1)).is_ok())
        .count();
    assert_eq!(stale, 1, "the stale one is dropped, the current one kept");
    rig.shell.handle(Msg::Event(Event::MenuClosed));
    let closed = ends
        .iter()
        .filter(|e| e.recv_timeout(Duration::from_secs(5)).is_ok())
        .count();
    assert_eq!(closed, 1, "closing ends the kept one");
}

// A poll asked for while one runs is not started beside it: it runs once, after the first one's
// result, however often it was asked for, and with the holders if any ask wanted them.
#[test]
fn t2_3_polls_are_single_flight() {
    let mut rig = Rig::new("polls");
    rig.shell.start(false, true);
    assert_eq!(Rig::count(&rig.polls), 1, "the start's poll");
    for _ in 0..3 {
        rig.shell.handle(Msg::Event(Event::Tick));
    }
    assert_eq!(Rig::count(&rig.polls), 1, "nothing beside the running poll");
    rig.until(|m| matches!(m, Msg::Event(Event::Polled { .. })));
    assert_eq!(
        Rig::count(&rig.polls),
        2,
        "one more after it, for all three"
    );
    rig.until(|m| matches!(m, Msg::Event(Event::Polled { .. })));
    rig.shell.handle(Msg::Event(Event::Tick));
    assert_eq!(
        Rig::count(&rig.polls),
        3,
        "idle again: a tick polls at once"
    );
}

// Probes are single-flight too: a retry while one runs never starts a second one beside it.
#[test]
fn t2_3_probes_are_single_flight() {
    let mut rig = Rig::new("probes");
    rig.shell.start(false, true);
    assert_eq!(Rig::count(&rig.probes), 1, "the start's probe");
    rig.cmd(Cmd::RetryHelper);
    rig.cmd(Cmd::RetryHelper);
    assert_eq!(Rig::count(&rig.probes), 1);
    rig.until(|m| matches!(m, Msg::Event(Event::HelperProbed(_))));
    assert_eq!(Rig::count(&rig.probes), 2);
    rig.until(|m| matches!(m, Msg::Event(Event::HelperProbed(_))));
    assert_eq!(Rig::count(&rig.probes), 2);
}

// Quit releases the local assertions and every guard, then exits.
#[test]
fn t8_5_quit_releases_everything_then_exits() {
    let mut rig = Rig::new("quit");
    active_session(&mut rig);
    rig.now.lock().expect("lock").awake += Duration::from_secs(2);
    let ui = rig.shell.handle(Msg::Event(Event::Quit));
    assert_eq!(ui, [super::Ui::Exit]);
    assert_eq!(rig.released(), [1]);
    assert_eq!(
        rig.local.lock().expect("lock").last(),
        Some(&KindSet::new()),
        "the local assertions are released"
    );
}

// An ignore's `until` is written in the zone's offset at that instant, not the reducer's 0.
#[test]
fn t7_4_an_ignore_until_is_written_in_local_time() {
    let mut rig = Rig::new("ignore");
    rig.shell.start(false, true);
    // 1_800_000_000 + 1 h is 2027-01-15 09:00 UTC, 03:00 at −06:00.
    rig.cmd(Cmd::Ignore(
        ProgramKey::cmd("claude"),
        IgnoreFor::For(Duration::from_hours(1)),
    ));
    let text = std::fs::read_to_string(rig.dir.join("config.toml")).expect("written");
    assert!(
        text.contains("until = \"2027-01-15T03:00:00-06:00\""),
        "{text}"
    );
}

// Only `--version` or `--help`, alone, is accepted; anything else is a usage error.
#[test]
fn t8_3_arguments() {
    let a = |v: &[&str]| parse_args(&v.iter().map(OsString::from).collect::<Vec<_>>());
    assert_eq!(a(&[]), Args::Run(None));
    assert_eq!(
        a(&["--instance-dir", "/tmp/d"]),
        Args::Run(Some(OsString::from("/tmp/d")))
    );
    assert_eq!(a(&["--instance-dir"]), Args::Bad);
    assert_eq!(a(&["--version"]), Args::Version);
    assert_eq!(a(&["--help"]), Args::Help);
    assert_eq!(a(&["-x"]), Args::Bad);
    assert_eq!(a(&["-h"]), Args::Bad);
    assert_eq!(a(&["-v"]), Args::Bad);
    assert_eq!(a(&["--version", "--help"]), Args::Bad);
    assert_eq!(super::version_line(), "caffeinate2-tray 1.0.0\n");
}

// Below 15 refuses; an unreadable version runs.
#[test]
fn l4_2_the_macos_15_check() {
    assert!(!macos_supported(Some(14)));
    assert!(macos_supported(Some(15)));
    assert!(macos_supported(Some(27)));
    assert!(macos_supported(None));
}

// DEV refuses while another tray of this user runs.
#[test]
fn t8_7_the_debug_guard_sees_only_other_trays() {
    assert_eq!(other_tray(10, &[10]), None);
    assert_eq!(other_tray(10, &[]), None);
    assert_eq!(other_tray(10, &[10, 42]), Some(42));
    assert_eq!(
        super::other_tray_message(42),
        "another caffeinate2-tray is running (pid 42); quit it first\n"
    );
}

// ───────────── Event sources ─────────────

// The hub's wakes reach the reducer: a quit signal exits, the timer ticks (which polls), and a
// notification polls.
#[test]
fn wakes_quit_tick_and_poll() {
    let mut rig = Rig::new("wakes");
    rig.shell.start(false, true);
    rig.until(|m| matches!(m, Msg::Event(Event::Polled { .. })));
    let polls = Rig::count(&rig.polls);
    rig.shell.handle(Msg::Wake(vec![Wake::Timer]));
    assert_eq!(Rig::count(&rig.polls), polls + 1, "the tick polls");
    rig.until(|m| matches!(m, Msg::Event(Event::Polled { .. })));
    rig.shell
        .handle(Msg::Wake(vec![Wake::Power, Wake::Assertions]));
    assert_eq!(Rig::count(&rig.polls), polls + 2, "one poll for both");
    rig.until(|m| matches!(m, Msg::Event(Event::Polled { .. })));
    let ui = rig.shell.handle(Msg::Wake(vec![Wake::Quit, Wake::Timer]));
    assert_eq!(ui, [Ui::Exit]);
}

// A settings change is read back; the tray's own write is not, though it wakes the hub too.
#[test]
fn settings_wakes_read_back_only_changes() {
    let mut rig = Rig::new("settings-wake");
    rig.shell.start(false, true);
    rig.until(|m| matches!(m, Msg::Event(Event::Polled { .. })));
    std::fs::write(rig.dir.join("config.toml"), "[watch]\nenabled = true\n").expect("write");
    rig.shell.handle(Msg::Wake(vec![Wake::Settings]));
    rig.until(|m| matches!(m, Msg::Event(Event::ConfigChanged(_))));
    assert!(rig.shell.model().config.watch.enabled);
    rig.cmd(Cmd::SetWatch(false));
    rig.until(|m| matches!(m, Msg::Event(Event::SaveDone(_))));
    rig.shell.handle(Msg::Wake(vec![Wake::Settings]));
    assert!(
        rig.inbox.try_recv().is_err(),
        "the tray's own write is not read back"
    );
    assert!(!rig.shell.model().config.watch.enabled);
}

// A poll that read the lid before the lid's notification arrived does not undo it.
#[test]
fn a_stale_poll_keeps_the_notified_lid() {
    let mut rig = Rig::new("lid");
    rig.shell.start(false, true);
    // The start's poll has run (inline) and its result waits in the inbox, read with the lid
    // open; the lid closes before it is handled.
    rig.shell.handle(Msg::Event(Event::Lid {
        closed: true,
        causes_sleep: true,
    }));
    assert!(rig.shell.model().sys.lid_closed);
    rig.until(|m| matches!(m, Msg::Event(Event::Polled { .. })));
    assert!(
        rig.shell.model().sys.lid_closed,
        "the stale poll kept the lid"
    );
    // The poll the lid asked for started after it and is believed (the fake reads it open).
    rig.until(|m| matches!(m, Msg::Event(Event::Polled { .. })));
    assert!(!rig.shell.model().sys.lid_closed);
}

// End to end without AppKit: the hub's timer, armed with the shell's next wake, fires and its
// drain ticks the shell.
#[test]
fn the_hub_timer_drives_the_shell() {
    let mut rig = Rig::new("hub");
    let mut hub = Hub::new(rig.dir.join("config.toml"), &[]).expect("hub");
    rig.shell.start(false, true);
    rig.until(|m| matches!(m, Msg::Event(Event::Polled { .. })));
    assert_eq!(rig.shell.next_wake(), None, "idle: no timer");
    rig.shell.handle(Msg::Event(Event::MenuOpened));
    rig.until(|m| matches!(m, Msg::Event(Event::Polled { .. })));
    let wake = rig.shell.next_wake().expect("the menu refreshes");
    assert!(wake <= crate::core::MENU_REFRESH + Duration::from_millis(5));
    // Armed sooner than asked for, to keep the test short.
    hub.arm(Some(Duration::from_millis(10))).expect("arm");
    let mut wakes = Vec::new();
    let give_up = caffeinate2_sys::clock::monotonic() + Duration::from_secs(5);
    while wakes.is_empty() && caffeinate2_sys::clock::monotonic() < give_up {
        std::thread::yield_now();
        wakes = hub.drain();
    }
    assert_eq!(wakes, [Wake::Timer]);
    let polls = Rig::count(&rig.polls);
    rig.shell.handle(Msg::Wake(wakes));
    assert_eq!(Rig::count(&rig.polls), polls + 1);
}
