//! The `SystemProbe` seam: everything `caff status` reads (assertions, `SleepDisabled`, lid, power,
//! thermal, helper greeting and STATUS, the ownership record, the tray process, settings), with the
//! real implementation and the injected one the golden tests use.
//!
//! Everything here only reads: no assertion is created, no file written, and the helper is asked
//! one STATUS, from which the verdict is judged too, so a hung helper costs one
//! timeout and the verdict cannot disagree with the holds shown.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use libcaff::AssertionInfo;

use crate::attribution::Viewer;
use crate::attribution::live::LiveProcesses;
use crate::context::Context;
use crate::login_item::{self, AppRecord, State};
use crate::settings::{self, ConfigRead, Syntax};
use caffeinate2_ipc::client::{self, ClientError, HelperStatus, Verdict};
use caffeinate2_sys::paths::record_claims_ownership;
use caffeinate2_sys::system::{self, Power, ThermalLevel};
use caffeinate2_sys::user;
use jiff::tz::TimeZone;
use toml::Spanned;
use toml::de::{DeTable, DeValue};

/// What one `caff status` saw. `P` answers the attribution chain's process questions.
#[derive(Debug)]
pub struct SystemProbe<P> {
    /// `caffeinate2.version`.
    pub version: &'static str,
    /// When the assertions were read.
    pub generated_at: SystemTime,
    /// The local zone, for the RFC 3339 timestamps.
    pub zone: TimeZone,
    /// The assertions in `snapshot()` order, or the `IOReturn` of a failed snapshot, for "could not
    /// read power assertions" (`None` when the call gave none).
    pub assertions: Result<Vec<AssertionInfo>, Option<libcaff::IoReturn>>,
    /// The real `SleepDisabled`; `None` when it cannot be read.
    pub sleep_disabled: Option<bool>,
    pub lid_closed: Option<bool>,
    /// `None` when the power sources cannot be read.
    pub power: Option<Power>,
    pub thermal: Option<ThermalLevel>,
    /// The one STATUS.
    pub helper: Result<HelperStatus, ClientError>,
    /// The verdict on the helper, judged from `helper`'s greeting (`client::judge`): a helper that
    /// greets but refuses or does not answer STATUS is not running.
    pub verdict: Verdict,
    /// The ownership record exists and is not stamped `cleared`.
    pub record_owned: bool,
    /// This uid's `caffeinate2-tray` pids.
    pub tray_pids: Vec<i32>,
    pub login_item: State,
    /// caffeinate2.app's own login item, as the app last recorded it.
    pub login_app: Option<AppRecord>,
    pub settings_path: PathBuf,
    pub settings: SettingsFile,
    pub viewer: Viewer,
    pub processes: P,
}

/// Reads the running system for `ctx`. The assertions are read after the helper, so the
/// processes behind them are attributed right after, not after a slow helper.
#[must_use]
pub fn read(ctx: &Context) -> SystemProbe<LiveProcesses> {
    let helper = client::status(&ctx.instance);
    let verdict = client::judge(helper.as_ref().map(|h| &h.greeting), client::local_build());
    let record_owned = record_claims_ownership(&ctx.instance.record);
    let tray_pids: Vec<i32> = system::tray_process(&ctx.user.tray_lock)
        .into_iter()
        .collect();
    let viewer = Viewer {
        uid: user::uid(),
        tray_pid: tray_pids.first().copied(),
        home: ctx.home.clone(),
    };
    let domain = system::RootDomain::read();
    let generated_at = SystemTime::now();
    let assertions = {
        let _span = caffeinate2_sys::signpost::Span::begin(c"snapshot");
        libcaff::snapshot().map_err(|e| e.code())
    };
    SystemProbe {
        version: env!("CARGO_PKG_VERSION"),
        generated_at,
        zone: TimeZone::system(),
        assertions,
        sleep_disabled: domain.as_ref().ok().and_then(|d| d.sleep_disabled().ok()),
        lid_closed: domain.ok().and_then(|d| d.clamshell_closed()),
        power: system::power().ok(),
        thermal: system::thermal(),
        helper,
        verdict,
        record_owned,
        tray_pids,
        login_item: login_item::state(&ctx.login_item),
        login_app: login_item::read_app_record(&ctx.user.login_app),
        settings_path: ctx.user.config.clone(),
        settings: SettingsFile::read(&ctx.user.config),
        viewer,
        processes: LiveProcesses,
    }
}

/// The settings file as `caff status` reads it: what [`settings::read`] makes of it, and what
/// `status` needs besides to say which Lid-Closed Mode limits are defaults.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsFile {
    /// A file is there. Without one every setting is at its default.
    pub present: bool,
    pub read: Result<ConfigRead, Syntax>,
    /// The `[lid_closed]` keys the file sets, valid or not, in file order.
    pub lid_closed_keys: Vec<String>,
}

impl SettingsFile {
    /// Reads and parses the file at `path`, as [`settings::read`] does.
    #[must_use]
    pub fn read(path: &Path) -> SettingsFile {
        match settings::read_text(path) {
            Ok(Some(text)) => SettingsFile::parse(&text),
            Ok(None) => SettingsFile::missing(),
            Err(e) => SettingsFile {
                present: true,
                read: Err(e),
                lid_closed_keys: Vec::new(),
            },
        }
    }

    /// No file: every setting at its default.
    #[must_use]
    pub fn missing() -> SettingsFile {
        SettingsFile {
            present: false,
            read: Ok(ConfigRead::default()),
            lid_closed_keys: Vec::new(),
        }
    }

    /// A file with this text.
    #[must_use]
    pub fn parse(text: &str) -> SettingsFile {
        let read = settings::parse(text);
        // A second, cheap parse of a small file, so `settings` keeps its one result type.
        let lid_closed_keys = match DeTable::parse(text) {
            Ok(doc) => match doc.get_ref().get("lid_closed").map(Spanned::get_ref) {
                Some(DeValue::Table(t)) => t.keys().map(|k| k.get_ref().to_string()).collect(),
                _ => Vec::new(),
            },
            Err(_) => Vec::new(),
        };
        SettingsFile {
            present: true,
            read,
            lid_closed_keys,
        }
    }
}
