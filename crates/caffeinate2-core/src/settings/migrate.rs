//! The one-time move of 0.9's `tray.toml` to `config.toml`, which the menu bar app runs at every
//! start before reading its settings. It runs only while `config.toml` does not exist, writes it
//! with one create-only link (so it never replaces a file written meanwhile), then archives the
//! old file as `tray.toml.0.9-migrated`; a second run finds `config.toml` and does nothing.
//!
//! 0.9 wrote `version`, `modes` (or the older single `mode`), `time_limit_secs`, `wait_for_apps`,
//! `upgrade_external` and `ignored_apps` with serde; each is read on its own, so one bad value
//! loses only itself.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use jiff::tz::TimeZone;
use serde::Deserialize;

use super::{ConfigEdit, IgnoreRule, Opt, Until};
use crate::attribution::ProgramKey;
use crate::duration::{self, When};
use caffeinate2_sys::fs::{self as sys_fs, Durability};

/// The suffix the old file is archived under.
pub const ARCHIVE_SUFFIX: &str = ".0.9-migrated";

/// What [`migrate`] did, for one log line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Migrated {
    /// `config.toml` exists, or there is no `tray.toml`.
    Nothing,
    /// Written; `summary` lists what carried over and what was retired.
    Done { summary: String },
    /// Nothing written (`tray.toml` is unreadable or not TOML, or the write failed); retried at
    /// the next start.
    Failed(String),
}

/// 0.9's `SleepMode`, as it serialized.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Mode {
    Display,
    Disk,
    System,
    SystemOnAc,
    UserActive,
    Entirely,
}

/// 0.9's `WatchTarget`: only its name is kept, for the log line.
#[derive(Debug, Deserialize)]
struct Target {
    name: String,
}

/// The edits that carry `text`, a 0.9 `tray.toml`, over to a new `config.toml`, and the summary.
/// `app_id` finds the bundle id of an app by its name (`ignored_apps` held IOKit process names).
///
/// # Errors
/// The TOML error when `text` does not parse.
pub fn edits(
    text: &str,
    app_id: &dyn Fn(&str) -> Option<String>,
) -> Result<(Vec<ConfigEdit>, String), String> {
    let root: toml::Table = toml::from_str(text).map_err(|e| e.message().to_owned())?;
    let field = |key: &str| root.get(key).cloned();
    let mut edits = Vec::new();
    let mut notes = Vec::new();

    let mut modes: Vec<Mode> = field("modes")
        .and_then(|v| v.try_into().ok())
        .unwrap_or_default();
    modes.extend(field("mode").and_then(|v| v.try_into::<Mode>().ok()));
    let mut opts: Vec<Opt> = modes
        .into_iter()
        .filter_map(|m| match m {
            Mode::Display => Some(Opt::ScreenOn),
            Mode::Disk => Some(Opt::Disks),
            Mode::SystemOnAc => Some(Opt::PluggedInOnly),
            Mode::UserActive => Some(Opt::ScreenUnlocked),
            Mode::Entirely => Some(Opt::LidClosed),
            Mode::System => None,
        })
        .collect();
    opts.sort();
    opts.dedup();
    for opt in opts {
        notes.push(format!("options.{} = true", opt.key()));
        edits.push(ConfigEdit::SetOption(opt, true));
    }

    if field("upgrade_external").and_then(|v| v.as_bool()) == Some(true) {
        notes.push("watch.enabled = true".to_owned());
        edits.push(ConfigEdit::SetWatch(true));
    }

    if let Some(secs) = field("time_limit_secs").and_then(|v| v.as_integer())
        && let Ok(secs @ 1..=duration::MAX_SECS) = u64::try_from(secs)
    {
        let recent = When::Duration(secs).to_string();
        notes.push(format!("recent = [\"{recent}\"]"));
        edits.push(ConfigEdit::SetRecent(vec![recent]));
    }

    let ignored: Vec<String> = field("ignored_apps")
        .and_then(|v| v.try_into().ok())
        .unwrap_or_default();
    for name in ignored {
        let name = name.trim();
        if name.is_empty() {
            continue;
        }
        let program = match app_id(name) {
            Some(id) => ProgramKey::app(&id),
            None => ProgramKey::cmd(name),
        };
        notes.push(format!("ignored {program}"));
        edits.push(ConfigEdit::Ignore(IgnoreRule {
            program,
            name: Some(name.to_owned()),
            until: Until::Always,
        }));
    }

    let waited: Vec<Target> = field("wait_for_apps")
        .and_then(|v| v.try_into().ok())
        .unwrap_or_default();
    if !waited.is_empty() {
        let names: Vec<&str> = waited.iter().map(|t| t.name.as_str()).collect();
        notes.push(format!("retired wait_for_apps ({})", names.join(", ")));
    }
    if notes.is_empty() {
        notes.push("all defaults".to_owned());
    }
    Ok((edits, notes.join(", ")))
}

/// Moves `legacy` (0.9's `tray.toml`) to `config` when `config` does not exist yet.
pub fn migrate(
    config: &Path,
    legacy: &Path,
    zone: &TimeZone,
    app_id: &dyn Fn(&str) -> Option<String>,
) -> Migrated {
    if fs::symlink_metadata(config).is_ok() {
        return Migrated::Nothing;
    }
    let text = match super::read_text(legacy) {
        Ok(Some(text)) => text,
        Ok(None) => return Migrated::Nothing,
        Err(e) => return Migrated::Failed(format!("{}: {}", legacy.display(), e.msg)),
    };
    let (edits, summary) = match edits(&text, app_id) {
        Ok(found) => found,
        Err(e) => return Migrated::Failed(format!("{}: {e}", legacy.display())),
    };
    let written = super::apply(None, &edits, 0, zone)
        .map_err(|e| io::Error::other(e.msg))
        .and_then(|new| create(config, &new));
    match written {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => return Migrated::Nothing,
        Err(e) => return Migrated::Failed(format!("{}: {e}", config.display())),
    }
    let mut archive = legacy.as_os_str().to_owned();
    archive.push(ARCHIVE_SUFFIX);
    let summary = match fs::rename(legacy, PathBuf::from(&archive)) {
        Ok(()) => summary,
        Err(e) => format!("{summary}; could not archive {}: {e}", legacy.display()),
    };
    Migrated::Done { summary }
}

/// Writes `text` to `path` only if nothing is there: a temp file linked into place, which fails
/// with `AlreadyExists` instead of replacing a file another writer made.
fn create(path: &Path, text: &str) -> io::Result<()> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        fs::create_dir_all(dir)?;
    }
    sys_fs::atomic_write_with(
        path,
        text.as_bytes(),
        0o644,
        Durability::File,
        |temp, target| {
            fs::hard_link(temp, target)?;
            let _ = fs::remove_file(temp);
            Ok(())
        },
    )
}

/// The bundle id of the app named `name` in the usual folders (`home`'s `Applications` too), as
/// 0.9's `ignored_apps` held the IOKit process name, which is an app's bundle name.
#[must_use]
pub fn app_id_in_folders(name: &str, home: Option<&Path>) -> Option<String> {
    if name.is_empty() || name.contains('/') {
        return None;
    }
    let mut dirs: Vec<PathBuf> = [
        "/Applications",
        "/Applications/Utilities",
        "/System/Applications",
        "/System/Applications/Utilities",
    ]
    .into_iter()
    .map(PathBuf::from)
    .collect();
    dirs.extend(home.map(|h| h.join("Applications")));
    dirs.into_iter()
        .map(|d| d.join(format!("{name}.app")))
        .filter(|app| app.is_dir())
        .find_map(|app| libcaff::AppBundle::containing(&app)?.bundle_id)
}

#[cfg(test)]
mod tests;
