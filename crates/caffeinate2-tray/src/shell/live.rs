//! The shell's live [`Host`], [`Backend`] and [`Helper`]: the real clocks, system reads and
//! attribution, the library's assertions, the login item, the log, and the helper client.

use std::path::PathBuf;
use std::sync::{Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use libcaff::{Assertion, Builder, Kind};

use super::login::{Login, app_bundle};
use super::{Backend, Helper, Host};
use crate::core::{self, KindSet, Level, LocalError, Now, Other, System, Timestamp};
use caffeinate2_core::attribution::live::{LiveProcesses, holder};
use caffeinate2_core::attribution::{Attribution, Attributor, Holder, Viewer};
use caffeinate2_core::login_item::{self, AppRecord, LoginItem};
use caffeinate2_core::sessions::{self, Record};
use caffeinate2_ipc::client::{
    self, ClientError, Connection, Elevation, Hold, HoldEvent, HoldOptions, InstallError, Verdict,
    WeakConnection,
};
use caffeinate2_sys::paths::{self, Instance};
use caffeinate2_sys::system;
use caffeinate2_sys::{clock, user};

const LOCAL_NAME: &str = "caffeinate2 menu bar";

/// The helper client for one instance. Every hold, the session's and each watched program's,
/// shares one connection, opened by the first hold and closed with the last.
#[derive(Debug)]
pub struct LiveHelper {
    inst: Instance,
    /// `caff start`'s session records.
    sessions: PathBuf,
    /// Locked across an open, so holds asked for at once still share one connection.
    conn: Mutex<WeakConnection>,
}

impl LiveHelper {
    #[must_use]
    pub fn new(inst: Instance, sessions: PathBuf) -> LiveHelper {
        LiveHelper {
            inst,
            sessions,
            conn: Mutex::default(),
        }
    }

    /// The shared connection while a hold keeps it open and it has not given up, else a new one.
    fn connection(&self) -> Result<Connection, ClientError> {
        let mut weak = self.conn.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(conn) = weak.upgrade().filter(Connection::is_open) {
            return Ok(conn);
        }
        let conn = Connection::open(&self.inst, client::GREETING_TIMEOUT)?;
        *weak = conn.downgrade();
        Ok(conn)
    }
}

impl Helper for LiveHelper {
    type Guard = Hold;

    /// Asks on the shared connection without waiting for the helper: the first event, a refusal
    /// included, reaches `on_event` like every later one. The client answers on its own, within
    /// 5 s, or by the end of its 30 s reconnect window when the connection is down.
    fn hold(
        &self,
        opts: HoldOptions,
        on_event: Box<dyn FnMut(HoldEvent) + Send>,
    ) -> Result<Hold, ClientError> {
        self.connection()?.acquire(opts, on_event)
    }

    fn update(&self, guard: &Hold, opts: HoldOptions) -> Result<(), ClientError> {
        guard.update(opts)
    }

    fn probe(&self) -> (Verdict, Option<usize>) {
        match client::status(&self.inst) {
            Ok(s) => (
                client::judge(Ok(&s.greeting), client::local_build()),
                Some(s.status.holds.len()),
            ),
            Err(e) => (client::judge(Err(&e), client::local_build()), None),
        }
    }

    fn others(&self) -> Vec<Other> {
        let holds = client::status(&self.inst)
            .map(|s| s.status.holds)
            .unwrap_or_default();
        let me = i32::try_from(std::process::id()).unwrap_or(-1);
        core::others(&holds, sessions::records(&self.sessions), me, user::uid())
    }

    /// A connection of its own: a subscription lasts as long as its connection (there is no
    /// unsubscribe), and the holds' shared one may outlive the menu.
    fn watch_others(
        &self,
        mut on_others: Box<dyn FnMut(Vec<Other>) + Send>,
    ) -> Option<Box<dyn Send>> {
        let conn = Connection::open(&self.inst, client::GREETING_TIMEOUT).ok()?;
        let sessions = self.sessions.clone();
        let me = i32::try_from(std::process::id()).unwrap_or(-1);
        let uid = user::uid();
        conn.subscribe(move |status| {
            on_others(core::others(
                &status.holds,
                sessions::records(&sessions),
                me,
                uid,
            ));
        })
        .ok()?;
        Some(Box::new(conn))
    }

    fn stop_session(&self, record: &Record) -> Result<(), String> {
        sessions::stop(record).map_err(|e| e.to_string())
    }

    fn uninstall(&self) -> Result<(), InstallError> {
        client::uninstall(&self.inst, Elevation::AdminDialog)
    }

    fn install(&self) -> Result<(), InstallError> {
        client::install(&self.inst, Elevation::AdminDialog).map(|_| ())
    }
}

/// The main thread's view of the running system: the clocks, the log, and the app's own login
/// item (`SMAppService`, main thread only).
#[derive(Debug)]
pub struct LiveHost {
    login: Login,
    clock12: bool,
    /// `login-item.json`, and what was last written to it.
    record: PathBuf,
    recorded: Option<AppRecord>,
}

impl LiveHost {
    /// `clock12`: the locale's clock, which only AppKit's side can read. `record` is
    /// `UserPaths::login_app`, which the app keeps current for `caff` (an `SMAppService`
    /// registration is visible to the app alone).
    #[must_use]
    pub fn new(login: Login, clock12: bool, record: PathBuf) -> LiveHost {
        let mut host = LiveHost {
            login,
            clock12,
            record,
            recorded: None,
        };
        host.keep_record();
        host
    }

    /// Writes the app's login item to the record when it changed; a bare binary writes nothing.
    fn keep_record(&mut self) {
        let Some(now) = self.login.app_record(app_bundle()) else {
            return;
        };
        if self.recorded.as_ref() == Some(&now) {
            return;
        }
        match login_item::write_app_record(&self.record, &now) {
            Ok(()) => self.recorded = Some(now),
            Err(e) => {
                let line = format!("{}: {e}", self.record.display());
                crate::logging::log(Level::Warn, &line);
            }
        }
    }
}

/// The clocks, as every live host reads them.
#[must_use]
pub(super) fn live_now() -> Now {
    let wall = Timestamp(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default(),
    );
    Now {
        awake: clock::uptime(),
        cont: clock::monotonic(),
        wall,
    }
}

impl Host for LiveHost {
    fn now(&self) -> Now {
        live_now()
    }

    fn log(&mut self, level: Level, message: &str) {
        crate::logging::log(level, message);
    }

    fn clock12(&self) -> bool {
        self.clock12
    }

    fn app_login(&mut self, set: Option<bool>) -> Option<(bool, Option<String>)> {
        self.login.app.as_ref()?;
        let answer = match set {
            Some(on) => self.login.set(on, login_item::tray_program),
            None => (self.login.present(), None),
        };
        self.keep_record();
        Some(answer)
    }
}

/// The running system, as the tray's worker reads and changes it.
#[derive(Debug)]
pub struct LiveBackend {
    /// The helper's ownership record.
    record: PathBuf,
    /// The launch agent: a bare binary's login item.
    agent: LoginItem,
    /// The last reads: a failed read keeps the last value.
    last: System,
    attributor: Attributor,
    viewer: Viewer,
    /// The tray's own assertions, in `Kind::ALL` order.
    local: Vec<Assertion>,
}

impl LiveBackend {
    #[must_use]
    pub fn new(inst: &Instance, agent: LoginItem, home: Option<PathBuf>) -> LiveBackend {
        LiveBackend {
            record: inst.record.clone(),
            agent,
            last: System::default(),
            attributor: Attributor::new(),
            viewer: Viewer {
                uid: user::uid(),
                tray_pid: i32::try_from(std::process::id()).ok(),
                home,
            },
            local: Vec::new(),
        }
    }

    /// The watcher's attribution of one poll's holders, each with its assertion's kind: the
    /// running processes through [`LiveProcesses`], this tray as the viewer, the cache kept across
    /// polls. A holder that cannot be attributed is left out.
    pub fn attribute(&mut self, holders: &[(Holder<'_>, Kind)]) -> Vec<(Attribution, Kind)> {
        let facts: Vec<Holder<'_>> = holders.iter().map(|&(h, _)| h).collect();
        self.attributor
            .poll(&facts, &LiveProcesses, &self.viewer)
            .into_iter()
            .zip(holders)
            .filter_map(|(who, &(_, kind))| Some((who?, kind)))
            .collect()
    }
}

impl Backend for LiveBackend {
    fn system(&mut self) -> System {
        let s = &mut self.last;
        // One root-domain read for the setting and the lid.
        let domain = system::RootDomain::read().ok();
        if let Some(Ok(disabled)) = domain.as_ref().map(system::RootDomain::sleep_disabled) {
            s.sleep_disabled = disabled;
        }
        s.owned = paths::record_claims_ownership(&self.record);
        if let Ok(power) = system::power() {
            s.on_ac = power.on_ac;
            s.battery = power.battery_percent;
        }
        s.thermal = system::thermal();
        // Both facts as read, false when unread: the tray only words its menu by them.
        s.lid_closed = domain.and_then(|d| d.clamshell_closed()).unwrap_or(false);
        s.clamshell_causes_sleep = domain
            .and_then(|d| d.clamshell_causes_sleep())
            .unwrap_or(false);
        *s
    }

    fn holders(&mut self) -> Option<Vec<(Attribution, Kind)>> {
        let snapshot = {
            let _span = caffeinate2_sys::signpost::Span::begin(c"snapshot");
            libcaff::snapshot().ok()?
        };
        let active: Vec<(Holder<'_>, Kind)> = snapshot
            .iter()
            .filter(|a| a.active)
            .filter_map(|a| Some((holder(a), a.kind?)))
            .collect();
        Some(self.attribute(&active))
    }

    fn set_local(&mut self, want: &KindSet, details: &str) -> Result<KindSet, LocalError> {
        let builder = Builder::new(LOCAL_NAME).details(details);
        let mut fresh = Vec::new();
        for &kind in Kind::ALL.iter().filter(|k| want.contains(k)) {
            match builder.acquire(kind) {
                Ok(a) => fresh.push(a),
                Err(e) => {
                    return Err(LocalError {
                        kind,
                        code: e.code(),
                    });
                }
            }
        }
        // The old assertions go only now, after the new ones exist (make-before-break).
        self.local = fresh;
        Ok(want.clone())
    }

    fn login_item(&mut self, set: Option<bool>) -> (bool, Option<String>) {
        let login = Login::agent(self.agent.clone());
        if let Some(on) = set {
            return login.set(on, login_item::tray_program);
        }
        super::migrate::repair_plist(&self.agent, login_item::tray_program, &mut |l, m| {
            crate::logging::log(l, &m);
        });
        (login.present(), None)
    }
}
