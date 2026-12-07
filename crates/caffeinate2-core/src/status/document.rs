//! The `--json` document, schema 1, built from a probe snapshot with keys in the documented order:
//! `lid_closed` and `not_lid_closed`, `prevented`, helper fields and the stability promise. Golden
//! files in `tests/golden/status_json/` are the schema contract.
//!
//! [`report`] judges the probe once (attribution, `lid_closed`, `not_lid_closed`, the helper's
//! state, the effective `[lid_closed]` limits); [`json`] serializes schema 1 from that judgement
//! with serde, [`ndjson`] the same document on one line for `--watch`, and `human` renders the
//! same judgement.

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use caffeinate2_sys::kind::{self, Kind};
use serde::Serialize;
use serde::ser::{SerializeMap, Serializer};

use super::probe::{SettingsFile, SystemProbe};
use crate::attribution::{Attribution, Attributor, Holder, Processes, ProgramKey};
use crate::login_item::{AppRecord, State};
use crate::settings::{Config, LidClosedLimits, ValueWarning};
use crate::watch::{self, Policy, Reason};
use caffeinate2_ipc::client::{ClientError, HelperStatus, Limit, Verdict};
use caffeinate2_ipc::proto::StatusHold;
use caffeinate2_sys::system::{Power, ThermalLevel};
use jiff::tz::{Offset, TimeZone};
use libcaff::AssertionInfo;

/// The schema number; a breaking change is schema 2, only in caffeinate2 2.0.
pub const SCHEMA: i64 = 1;

/// What `caff status` reports, judged once for both outputs.
#[derive(Debug, Clone, PartialEq)]
pub struct Report {
    pub generated_at: String,
    pub version: &'static str,
    pub sleep_disabled: bool,
    /// `caffeinate2`, `other`, or `None` while sleep is not disabled.
    pub sleep_disabled_by: Option<&'static str>,
    pub lid_closed: Option<bool>,
    pub power: Option<Power>,
    pub thermal: Option<ThermalLevel>,
    /// Every active assertion, sorted by pid, then type.
    pub assertions: Vec<Row>,
    pub helper: Helper,
    /// The first `caffeinate2-tray` pid of this uid.
    pub menu_bar_pid: Option<i32>,
    pub login_item: State,
    /// caffeinate2.app's own login item (`SMAppService`), as the app last recorded it.
    pub login_app: Option<AppRecord>,
    pub config_path: PathBuf,
    /// The settings file's syntax error, `line N: msg`.
    pub config_error: Option<String>,
    /// A settings file is there.
    pub config_present: bool,
    /// The settings file's bad values, each at its default, in file order.
    pub config_warnings: Vec<ValueWarning>,
    /// The limits a new Lid-Closed Mode hold gets.
    pub limits: Limits,
}

/// The `[lid_closed]` keys, in the order the file template and the output list them.
pub const LIMIT_KEYS: [&str; 3] = ["battery_floor", "sleep_when_hot", "resume"];

/// The `[lid_closed]` limits in effect, and which of them are defaults.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Limits {
    pub values: LidClosedLimits,
    /// The keys at their default because the file sets no usable value for them (no file, an
    /// unusable file, the key left out, or a bad value), in [`LIMIT_KEYS`] order.
    pub defaulted: Vec<&'static str>,
    /// Those of `defaulted` whose value in the file is bad.
    pub invalid: Vec<&'static str>,
}

impl Report {
    /// Whether an active assertion of `kind` is held.
    #[must_use]
    pub fn prevents(&self, kind: Kind) -> bool {
        self.assertions
            .iter()
            .any(|row| row.asserted.kind == Some(kind))
    }
}

/// One assertion with its program and whether Lid-Closed Mode covers it.
#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    pub asserted: AssertionInfo,
    pub created_at: Option<String>,
    /// How long ago it was created, as of `generated_at`; `None` without a creation time.
    pub age: Option<Duration>,
    pub program: Program,
    /// The holder is a system program.
    pub system: bool,
    pub covered: bool,
    /// `None` exactly when `covered`.
    pub not_covered: Option<Reason>,
}

/// `assertions[].app`: the program the assertion is attributed to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Program {
    /// The subject pid.
    pub pid: i32,
    pub key: ProgramKey,
    pub name: String,
    pub bundle_id: Option<String>,
    /// The `.app` for an app, the subject's executable for a command.
    pub path: Option<PathBuf>,
}

/// The helper fields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Helper {
    pub state: Verdict,
    pub build: Option<String>,
    pub protocol: Option<u32>,
    pub error: Option<String>,
    /// The helper runs but this macOS cannot write `SleepDisabled`: it refuses every hold.
    pub unsupported: bool,
    pub stranded: bool,
    /// `None` when the helper did not answer.
    pub holds: Option<Vec<HoldRow>>,
}

/// One hold of the status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HoldRow {
    pub id: u64,
    pub name: String,
    /// The program key of an App Watcher hold; `None` for a session hold.
    pub program: Option<String>,
    pub paused: Option<Limit>,
    pub pid: Option<i32>,
    pub client_pid: i32,
    pub uid: u32,
    pub since: String,
    pub ends_at: Option<String>,
    /// What is left until `ends_at`, as of `generated_at` (zero once it has passed).
    pub remaining: Option<Duration>,
    pub battery_floor: u8,
    pub sleep_when_hot: bool,
    pub resume: bool,
}

/// Judges the probe.
///
/// # Errors
/// The `IOReturn` of a failed assertion snapshot.
pub fn report<P: Processes>(probe: &SystemProbe<P>) -> Result<Report, Option<libcaff::IoReturn>> {
    let assertions: Vec<&AssertionInfo> = probe
        .assertions
        .as_ref()
        .map_err(|code| *code)?
        .iter()
        .filter(|a| a.active)
        .collect();
    let offset = &probe.zone;
    let now_ms = unix_ms(probe.generated_at);
    let now_unix = now_ms.div_euclid(1000);
    let status = probe.helper.as_ref().ok();
    let holds = status.map_or(&[][..], |h| &h.status.holds[..]);
    // With a syntax error the tray keeps its last good `[watch]` and ignores, which status
    // cannot see, and `[lid_closed]` takes its defaults.
    let config = probe.settings.read.as_ref().ok().map(|r| &r.config);
    let limits = config.map_or_else(LidClosedLimits::default, |c| c.lid_closed);

    // One attribution poll: the assertions' holders, then each hold's on-behalf pid.
    let mut holders: Vec<Holder<'_>> = assertions
        .iter()
        .map(|a| Holder {
            pid: a.pid,
            on_behalf_of: a.on_behalf_of_pid,
            details: a.details.as_deref(),
        })
        .collect();
    holders.extend(holds.iter().filter_map(|h| {
        h.pid.map(|pid| Holder {
            pid,
            on_behalf_of: None,
            details: None,
        })
    }));
    let mut attributed = Attributor::new()
        .poll(&holders, &probe.processes, &probe.viewer)
        .into_iter();
    let per_assertion: Vec<_> = attributed.by_ref().take(assertions.len()).collect();
    let mut hold_keys = attributed.map(|a| a.map(|a| a.key));
    let hold_keys: Vec<Option<ProgramKey>> = holds
        .iter()
        .map(|h| h.pid.and_then(|_| hold_keys.next().flatten()))
        .collect();

    let ctx = Judge {
        config,
        limits,
        probe,
        status,
        hold_keys: &hold_keys,
        now_unix,
    };
    let mut rows: Vec<Row> = assertions
        .iter()
        .zip(per_assertion)
        .map(|(a, attr)| ctx.row(a, attr))
        .collect();
    rows.sort_by(|x, y| {
        (x.asserted.pid, &x.asserted.type_name).cmp(&(y.asserted.pid, &y.asserted.type_name))
    });

    let sleep_disabled = probe
        .sleep_disabled
        .or_else(|| status.and_then(|h| h.status.sleep_disabled))
        .unwrap_or(false);
    let owned = status.map_or(probe.record_owned, |h| h.status.owned);
    let unreachable = matches!(probe.verdict, Verdict::NotInstalled | Verdict::NotRunning);
    Ok(Report {
        generated_at: rfc3339_ms(now_ms, offset),
        version: probe.version,
        sleep_disabled,
        sleep_disabled_by: sleep_disabled.then_some(if owned { "caffeinate2" } else { "other" }),
        lid_closed: probe.lid_closed,
        power: probe.power,
        thermal: probe.thermal,
        assertions: rows,
        helper: Helper {
            state: probe.verdict,
            build: status.map(|h| h.greeting.build.clone()),
            protocol: match &probe.helper {
                Ok(h) => Some(h.greeting.proto),
                // 0: the first frame was not a greeting of ours.
                Err(ClientError::Incompatible { proto }) if *proto != 0 => Some(*proto),
                Err(_) => None,
            },
            error: status.and_then(|h| h.status.error.clone()),
            unsupported: status.is_some_and(|h| h.status.unsupported),
            stranded: probe.record_owned && unreachable && sleep_disabled,
            holds: status.map(|h| hold_rows(h, offset, now_ms)),
        },
        menu_bar_pid: probe.tray_pids.first().copied(),
        login_item: probe.login_item.clone(),
        login_app: probe.login_app.clone(),
        config_path: probe.settings_path.clone(),
        config_error: probe.settings.read.as_ref().err().map(|s| match s.line {
            Some(line) => format!("line {line}: {}", s.msg),
            None => s.msg.clone(),
        }),
        config_present: probe.settings.present,
        config_warnings: probe
            .settings
            .read
            .as_ref()
            .map_or_else(|_| Vec::new(), |r| r.warnings.clone()),
        limits: effective_limits(&probe.settings, limits),
    })
}

/// `values` with the keys that are at their default because the file does not set them usably.
fn effective_limits(file: &SettingsFile, values: LidClosedLimits) -> Limits {
    let Ok(read) = &file.read else {
        return Limits {
            values,
            defaulted: LIMIT_KEYS.to_vec(),
            invalid: Vec::new(),
        };
    };
    // A bad value is noted at its own key, or at `lid_closed` when that is not a table.
    let bad = |key: &str| {
        read.warnings
            .iter()
            .any(|w| w.key == "lid_closed" || w.key.strip_prefix("lid_closed.") == Some(key))
    };
    let set = |key: &str| file.lid_closed_keys.iter().any(|k| k == key);
    let defaulted = LIMIT_KEYS
        .into_iter()
        .filter(|k| !file.present || !set(k) || bad(k))
        .collect();
    let invalid = LIMIT_KEYS
        .into_iter()
        .filter(|k| file.present && bad(k))
        .collect();
    Limits {
        values,
        defaulted,
        invalid,
    }
}

struct Judge<'a, P> {
    /// `None` when the settings file does not parse.
    config: Option<&'a Config>,
    limits: LidClosedLimits,
    probe: &'a SystemProbe<P>,
    status: Option<&'a HelperStatus>,
    /// The attributed key of each STATUS hold's `pid`.
    hold_keys: &'a [Option<ProgramKey>],
    now_unix: i64,
}

impl<P: Processes> Judge<'_, P> {
    fn row(&self, a: &AssertionInfo, attr: Option<Attribution>) -> Row {
        let program = attr.as_ref().map_or_else(
            // The holder could not be read (it may just have exited): name it as powerd did.
            || {
                let name = a.process_name.clone().unwrap_or_else(|| a.name.clone());
                Program {
                    pid: a.pid,
                    key: ProgramKey::cmd(&name),
                    name,
                    bundle_id: None,
                    path: None,
                }
            },
            |attr| Program {
                pid: attr.subject,
                key: attr.key.clone(),
                name: attr.name.clone(),
                bundle_id: attr.app.as_ref().and_then(|app| app.bundle_id.clone()),
                path: match &attr.app {
                    Some(app) => Some(app.path.clone()),
                    None => attr.path.clone(),
                },
            },
        );
        let system = attr.is_some_and(|attr| attr.system);
        let covered = self.covered(a, &program);
        let not_covered = (!covered).then(|| self.why_not(a, &program, system));
        let now_ms = unix_ms(self.probe.generated_at);
        Row {
            created_at: a.created.map(|t| rfc3339_ms(unix_ms(t), &self.probe.zone)),
            age: a.created.map(|t| millis(now_ms.saturating_sub(unix_ms(t)))),
            asserted: a.clone(),
            program,
            system,
            covered,
            not_covered,
        }
    }

    /// The STATUS holds that cover the assertion, active or paused, matched by structure, never
    /// by name. An App Watcher hold (one with a `program`) covers its program's assertions. A
    /// session hold covers the assertions of its client (`caff -e`, the menu bar's own session)
    /// and, when it was taken on behalf of a pid (`caff -e <command>`, `caff -e -w`), those of
    /// that pid and of the program it belongs to.
    fn covering(&self, a: &AssertionInfo, program: &Program) -> Vec<&StatusHold> {
        let Some(status) = self.status else {
            return Vec::new();
        };
        status
            .status
            .holds
            .iter()
            .zip(self.hold_keys)
            .filter(|(h, key)| match &h.program {
                Some(p) => p == program.key.as_str(),
                None => {
                    h.client_pid == a.pid
                        || h.pid.is_some_and(|pid| {
                            pid == a.pid
                                || pid == program.pid
                                || Some(pid) == a.on_behalf_of_pid
                                || key.as_ref() == Some(&program.key)
                        })
                }
            })
            .map(|(h, _)| h)
            .collect()
    }

    /// Some active hold covers the assertion.
    fn covered(&self, a: &AssertionInfo, program: &Program) -> bool {
        self.covering(a, program).iter().any(|h| h.paused.is_none())
    }

    /// App Watcher's reasons (`crate::watch`, as the menu bar judges), except that a paused hold
    /// covering the assertion gives its cause right after `System`: the cause beats the watcher
    /// state, so a `caff -e` run paused at low battery with no menu bar reads `Battery`.
    fn why_not(&self, a: &AssertionInfo, program: &Program, system: bool) -> Reason {
        // With no menu bar App Watcher is off; with an unusable file it keeps its last good
        // settings, which status cannot see, so it is taken as on with no ignores.
        let policy = Policy {
            enabled: !self.probe.tray_pids.is_empty()
                && self.config.is_none_or(|c| c.watch.enabled),
            ignore: self.config.map_or(&[], |c| &c.ignore),
        };
        let eligible = policy.eligible(
            &program.key,
            watch::qualifies(a.kind),
            system,
            false,
            self.now_unix,
        );
        // Battery before heat, whatever order STATUS lists the holds in.
        let paused = self
            .covering(a, program)
            .iter()
            .filter_map(|h| h.paused)
            .min();
        let usable = matches!(
            self.probe.verdict,
            Verdict::Current | Verdict::Stale | Verdict::Unknown
        );
        match (eligible, paused) {
            (Err(r), _) if r <= Reason::System => r,
            (_, Some(Limit::Battery)) => Reason::Battery,
            (_, Some(Limit::Thermal)) => Reason::Thermal,
            (Err(r), None) => r,
            (Ok(()), None) => {
                watch::blocked(usable, self.probe.power, self.probe.thermal, self.limits)
                    .unwrap_or(Reason::Unknown)
            }
        }
    }
}

fn hold_rows(h: &HelperStatus, offset: &TimeZone, now_ms: i64) -> Vec<HoldRow> {
    // STATUS carries any u64; `rfc3339_ms` clamps what does not fit.
    let ms = |secs: u64| {
        i64::try_from(secs)
            .ok()
            .and_then(|s| s.checked_mul(1000))
            .unwrap_or(i64::MAX)
    };
    let at = |secs: u64| rfc3339_ms(ms(secs), offset);
    h.status
        .holds
        .iter()
        .map(|s| HoldRow {
            id: s.id,
            name: s.name.clone(),
            program: s.program.clone(),
            paused: s.paused,
            pid: s.pid,
            client_pid: s.client_pid,
            uid: s.uid,
            since: at(s.since),
            ends_at: s.deadline.map(at),
            remaining: s.deadline.map(|d| millis(ms(d).saturating_sub(now_ms))),
            battery_floor: s.floor,
            sleep_when_hot: s.thermal,
            resume: s.resume,
        })
        .collect()
}

/// The schema-1 document, pretty-printed with two-space indentation and no trailing newline.
#[must_use]
pub fn json(r: &Report) -> String {
    // Only strings key the maps, so serializing cannot fail.
    serde_json::to_string_pretty(&Doc::of(r)).unwrap_or_default()
}

/// The schema-1 document on one line, no trailing newline: one line of `--watch --json`.
#[must_use]
pub fn ndjson(r: &Report) -> String {
    serde_json::to_string(&Doc::of(r)).unwrap_or_default()
}

/// [`ndjson`] without `generated_at`: two reports with the same key print the same document but
/// for the time, so `--watch` prints only the first.
#[must_use]
pub fn change_key(r: &Report) -> String {
    let mut doc = Doc::of(r);
    doc.generated_at = "";
    serde_json::to_string(&doc).unwrap_or_default()
}

/// `ms` milliseconds as a duration, zero when negative.
fn millis(ms: i64) -> Duration {
    Duration::from_millis(u64::try_from(ms).unwrap_or(0))
}

#[derive(Serialize)]
struct Doc<'a> {
    schema: i64,
    generated_at: &'a str,
    caffeinate2: Version<'a>,
    system: SystemDoc<'a>,
    assertions: Vec<AssertionDoc<'a>>,
    helper: HelperDoc<'a>,
    menu_bar: MenuBarDoc<'a>,
    config: ConfigDoc<'a>,
}

#[derive(Serialize)]
struct Version<'a> {
    version: &'a str,
}

#[derive(Serialize)]
struct SystemDoc<'a> {
    sleep_disabled: bool,
    sleep_disabled_by: Option<&'static str>,
    lid: Option<&'static str>,
    power: PowerDoc,
    thermal: Option<&'static str>,
    prevented: Prevented<'a>,
}

#[derive(Serialize)]
struct PowerDoc {
    source: Option<&'static str>,
    battery_percent: Option<u8>,
}

/// `system.prevented`: one key per kind, in `kind::STATUS_ORDER`.
struct Prevented<'a>(&'a Report);

impl Serialize for Prevented<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut map = s.serialize_map(Some(kind::STATUS_ORDER.len()))?;
        for k in kind::STATUS_ORDER {
            map.serialize_entry(kind::info(k).json, &self.0.prevents(k))?;
        }
        map.end()
    }
}

#[derive(Serialize)]
struct AssertionDoc<'a> {
    pid: i32,
    process: Option<&'a str>,
    #[serde(rename = "type")]
    type_name: &'a str,
    kind: &'static str,
    name: &'a str,
    details: Option<&'a str>,
    created_at: Option<&'a str>,
    on_behalf_of_pid: Option<i32>,
    app: AppDoc<'a>,
    system: bool,
    lid_closed: bool,
    not_lid_closed: Option<&'static str>,
}

#[derive(Serialize)]
struct AppDoc<'a> {
    pid: i32,
    key: &'a str,
    name: &'a str,
    bundle_id: Option<&'a str>,
    path: Option<Cow<'a, str>>,
}

#[derive(Serialize)]
struct HelperDoc<'a> {
    state: &'static str,
    build: Option<&'a str>,
    protocol: Option<u32>,
    error: Option<&'a str>,
    unsupported: bool,
    stranded: bool,
    holds: Option<Vec<HoldDoc<'a>>>,
}

#[derive(Serialize)]
struct HoldDoc<'a> {
    id: u64,
    name: &'a str,
    /// `watch` for an App Watcher hold, `session` for any other.
    role: &'static str,
    program: Option<&'a str>,
    state: &'static str,
    pid: Option<i32>,
    client_pid: i32,
    uid: u32,
    since: &'a str,
    ends_at: Option<&'a str>,
    battery_floor: u8,
    sleep_when_hot: bool,
    resume: bool,
}

#[derive(Serialize)]
struct MenuBarDoc<'a> {
    running: bool,
    pid: Option<i32>,
    login_item: &'static str,
    app_login_item: Option<AppLoginDoc<'a>>,
}

#[derive(Serialize)]
struct AppLoginDoc<'a> {
    app: Cow<'a, str>,
    starts: bool,
    needs_approval: bool,
}

#[derive(Serialize)]
struct ConfigDoc<'a> {
    path: Cow<'a, str>,
    error: Option<&'a str>,
    exists: bool,
    warnings: Vec<WarningDoc<'a>>,
    lid_closed: LimitsDoc<'a>,
}

#[derive(Serialize)]
struct WarningDoc<'a> {
    key: &'a str,
    line: Option<usize>,
    error: &'a str,
}

/// `config.lid_closed`: the limits a new hold gets. `battery_floor` is 0 when off, as in a hold.
#[derive(Serialize)]
struct LimitsDoc<'a> {
    battery_floor: u8,
    sleep_when_hot: bool,
    resume: bool,
    defaulted: &'a [&'static str],
}

impl<'a> Doc<'a> {
    fn of(r: &'a Report) -> Doc<'a> {
        Doc {
            schema: SCHEMA,
            generated_at: &r.generated_at,
            caffeinate2: Version { version: r.version },
            system: SystemDoc {
                sleep_disabled: r.sleep_disabled,
                sleep_disabled_by: r.sleep_disabled_by,
                lid: r.lid_closed.map(|c| if c { "closed" } else { "open" }),
                power: PowerDoc {
                    source: r.power.map(|p| if p.on_ac { "ac" } else { "battery" }),
                    battery_percent: r.power.and_then(|p| p.battery_percent),
                },
                thermal: r.thermal.map(ThermalLevel::name),
                prevented: Prevented(r),
            },
            assertions: r.assertions.iter().map(assertion).collect(),
            helper: HelperDoc {
                state: verdict_name(r.helper.state),
                build: r.helper.build.as_deref(),
                protocol: r.helper.protocol,
                error: r.helper.error.as_deref(),
                unsupported: r.helper.unsupported,
                stranded: r.helper.stranded,
                holds: r
                    .helper
                    .holds
                    .as_ref()
                    .map(|holds| holds.iter().map(hold).collect()),
            },
            menu_bar: MenuBarDoc {
                running: r.menu_bar_pid.is_some(),
                pid: r.menu_bar_pid,
                login_item: login_item_name(&r.login_item),
                app_login_item: r.login_app.as_ref().filter(|a| a.registered).map(|a| {
                    AppLoginDoc {
                        app: a.app.to_string_lossy(),
                        starts: a.starts(),
                        needs_approval: a.needs_approval,
                    }
                }),
            },
            config: ConfigDoc {
                path: r.config_path.to_string_lossy(),
                error: r.config_error.as_deref(),
                exists: r.config_present,
                warnings: r
                    .config_warnings
                    .iter()
                    .map(|w| WarningDoc {
                        key: &w.key,
                        line: w.line,
                        error: &w.error,
                    })
                    .collect(),
                lid_closed: LimitsDoc {
                    battery_floor: r.limits.values.battery_floor.percent_or_zero(),
                    sleep_when_hot: r.limits.values.sleep_when_hot,
                    resume: r.limits.values.resume,
                    defaulted: &r.limits.defaulted,
                },
            },
        }
    }
}

fn assertion(row: &Row) -> AssertionDoc<'_> {
    let a = &row.asserted;
    let p = &row.program;
    AssertionDoc {
        pid: a.pid,
        process: a.process_name.as_deref(),
        type_name: &a.type_name,
        kind: kind::json_name(a.kind),
        name: &a.name,
        details: a.details.as_deref(),
        created_at: row.created_at.as_deref(),
        on_behalf_of_pid: a.on_behalf_of_pid,
        app: AppDoc {
            pid: p.pid,
            key: p.key.as_str(),
            name: &p.name,
            bundle_id: p.bundle_id.as_deref(),
            path: p.path.as_deref().map(Path::to_string_lossy),
        },
        system: row.system,
        lid_closed: row.covered,
        not_lid_closed: row.not_covered.map(Reason::name),
    }
}

fn hold(s: &HoldRow) -> HoldDoc<'_> {
    HoldDoc {
        id: s.id,
        name: &s.name,
        role: if s.program.is_some() {
            "watch"
        } else {
            "session"
        },
        program: s.program.as_deref(),
        state: match s.paused {
            None => "active",
            Some(Limit::Battery) => "paused_battery",
            Some(Limit::Thermal) => "paused_thermal",
        },
        pid: s.pid,
        client_pid: s.client_pid,
        uid: s.uid,
        since: &s.since,
        ends_at: s.ends_at.as_deref(),
        battery_floor: s.battery_floor,
        sleep_when_hot: s.sleep_when_hot,
        resume: s.resume,
    }
}

/// `helper.state`.
#[must_use]
pub const fn verdict_name(v: Verdict) -> &'static str {
    match v {
        Verdict::Current => "current",
        Verdict::Stale => "stale",
        Verdict::Unknown => "unknown",
        Verdict::NotInstalled => "not_installed",
        Verdict::NotRunning => "not_running",
        Verdict::NotAdmin => "not_admin",
        Verdict::Incompatible => "incompatible",
    }
}

/// `menu_bar.login_item`.
#[must_use]
pub const fn login_item_name(s: &State) -> &'static str {
    match s {
        State::On => "on",
        State::Off => "off",
        State::Broken { .. } => "broken",
    }
}

fn unix_ms(t: SystemTime) -> i64 {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => i64::try_from(d.as_millis()).unwrap_or(i64::MAX),
        Err(e) => -i64::try_from(e.duration().as_millis()).unwrap_or(i64::MAX),
    }
}

/// `YYYY-MM-DDTHH:MM:SS.mmm±HH:MM` (`Z` at offset 0): the instant `ms` (Unix milliseconds) in
/// `zone`, at the offset it has at that instant cut to whole minutes as RFC 3339 requires.
/// Instants outside `jiff`'s range (years -9999 to 9999) are clamped.
fn rfc3339_ms(ms: i64, zone: &TimeZone) -> String {
    let t = jiff::Timestamp::from_millisecond(ms).unwrap_or(if ms < 0 {
        jiff::Timestamp::MIN
    } else {
        jiff::Timestamp::MAX
    });
    let minutes = zone.to_offset(t).seconds() / 60;
    let offset = Offset::from_seconds(minutes * 60).unwrap_or(Offset::UTC);
    let format = if offset == Offset::UTC {
        "%Y-%m-%dT%H:%M:%S%.3fZ"
    } else {
        "%Y-%m-%dT%H:%M:%S%.3f%:z"
    };
    t.to_zoned_datetime(TimeZone::fixed(offset))
        .strftime(format)
        .to_string()
}

#[cfg(test)]
mod tests;
