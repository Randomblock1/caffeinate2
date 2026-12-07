//! Detached `caff` sessions' records: `<id>.json` in the user's `sessions` directory, written by
//! `caff start`'s session once it holds and removed when it ends; read by `caff list`, `caff
//! stop` and the menu bar app.
//!
//! Records are written whole (a hard link of a finished temp file, so a new id is claimed
//! atomically) and read without locks. A record names its process by pid and start time, so one
//! left behind by a killed session, or whose pid was reused, is recognised as stale and removed
//! by whoever reads it.

use std::fs::{self, DirBuilder};
use std::io;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use caffeinate2_sys::fs::{self as sys_fs, Durability};
use caffeinate2_sys::kqueue::{Events, Filter, Kqueue};
use caffeinate2_sys::proc;
use libcaff::ProcessInfo;

/// How long [`stop`] waits for a session to exit after SIGTERM.
pub const STOP_WAIT: Duration = Duration::from_secs(3);

/// One detached session, as `<id>.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    pub id: u32,
    pub pid: i32,
    /// The process's start time, microseconds since the epoch: with `pid`, its identity.
    pub started_us: i64,
    /// When the session began holding, seconds since the epoch.
    pub since: i64,
    /// When it ends by itself, seconds since the epoch; `None` until stopped or `-w`'s exit.
    pub ends: Option<i64>,
    /// `-w`'s pid.
    pub wait: Option<i32>,
    /// What it keeps awake, in words.
    pub keeps: Vec<String>,
    /// The command it runs, its words joined by spaces; `None` without one, and in a record
    /// written before 1.0 kept it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
}

impl Record {
    /// Whether the recorded process still runs: the pid exists with the recorded start time.
    #[must_use]
    pub fn alive(&self) -> bool {
        ProcessInfo::of(self.pid)
            .and_then(|p| p.started)
            .is_some_and(|t| micros(t) == Some(self.started_us))
    }
}

/// `t` in microseconds since the epoch, as a record's `started_us`.
#[must_use]
pub fn micros(t: SystemTime) -> Option<i64> {
    i64::try_from(t.duration_since(UNIX_EPOCH).ok()?.as_micros()).ok()
}

/// Where the record of session `id` lives in `dir`.
#[must_use]
pub fn record_path(dir: &Path, id: u32) -> PathBuf {
    dir.join(format!("{id}.json"))
}

/// Every record in `dir`, by id; unreadable files are skipped, stale records removed.
#[must_use]
pub fn records(dir: &Path) -> Vec<Record> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<Record> = entries
        .filter_map(Result::ok)
        .filter(|e| {
            let name = e.file_name();
            let name = name.to_string_lossy();
            name.strip_suffix(".json")
                .is_some_and(|stem| stem.parse::<u32>().is_ok())
        })
        .filter_map(|e| {
            let path = e.path();
            let record: Record = serde_json::from_slice(&fs::read(&path).ok()?).ok()?;
            if record.alive() {
                Some(record)
            } else {
                let _ = fs::remove_file(&path);
                None
            }
        })
        .collect();
    out.sort_by_key(|r| r.id);
    out
}

/// Claims the lowest free id above every live one and writes the record; returns the id.
///
/// # Errors
/// Creating the directory or writing the record failed, or no id was free.
pub fn create(dir: &Path, mut record: Record) -> io::Result<u32> {
    DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    let mut id = records(dir).iter().map(|r| r.id).max().unwrap_or(0) + 1;
    for _ in 0..1000 {
        record.id = id;
        let data = serde_json::to_vec(&record).map_err(io::Error::other)?;
        let target = record_path(dir, id);
        // A hard link fails with EEXIST instead of replacing another session's record.
        match sys_fs::atomic_write_with(&target, &data, 0o600, Durability::File, |tmp, to| {
            fs::hard_link(tmp, to)?;
            fs::remove_file(tmp)
        }) {
            Ok(()) => return Ok(id),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => id += 1,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::other("no free session id"))
}

/// Stops the session: SIGTERM, then up to [`STOP_WAIT`] for the exit. A session already gone is
/// stopped.
///
/// # Errors
/// The signal could not be sent, or the process did not exit in time.
pub fn stop(r: &Record) -> io::Result<()> {
    terminate(r.pid, STOP_WAIT, || r.alive())
}

/// SIGTERM to `pid`, then up to `wait` for its exit; `alive` says, once the wait is over, whether
/// it is still the process that was signalled. A process already gone has stopped.
///
/// # Errors
/// The signal could not be sent, or the process did not exit in time.
pub fn terminate(pid: i32, wait: Duration, alive: impl Fn() -> bool) -> io::Result<()> {
    let kq = Kqueue::new()?;
    if let Err(e) = kq.watch_exit(pid, 0) {
        // Gone already.
        return if e.raw_os_error() == Some(libc::ESRCH) {
            Ok(())
        } else {
            Err(e)
        };
    }
    proc::signal(pid, libc::SIGTERM)?;
    let mut events = Events::with_capacity(1);
    kq.wait(&mut events, Some(wait))?;
    if events.iter().any(|e| e.filter == Filter::Proc) || !alive() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "did not stop within {} s",
            wait.as_secs()
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::{Record, create, micros, records};

    fn record(pid: i32, started_us: i64) -> Record {
        Record {
            id: 0,
            pid,
            started_us,
            since: 1_800_000_000,
            ends: Some(1_800_003_600),
            wait: None,
            keeps: vec!["idle sleep".into()],
            command: None,
        }
    }

    fn me() -> Record {
        let pid = std::process::id().cast_signed();
        let started = libcaff::ProcessInfo::of(pid)
            .and_then(|p| p.started)
            .and_then(micros)
            .unwrap();
        record(pid, started)
    }

    #[test]
    fn ids_are_claimed_once_and_stale_records_go() {
        let dir = std::env::temp_dir().join(format!("caff-sessions-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(create(&dir, me()).unwrap(), 1);
        assert_eq!(create(&dir, me()).unwrap(), 2);
        // The same pid with another start time is a reused pid: stale.
        let stale = record(std::process::id().cast_signed(), 1);
        assert_eq!(create(&dir, stale).unwrap(), 3);
        std::fs::write(dir.join("junk.json"), b"{").unwrap();
        std::fs::write(dir.join("9.json"), b"not json").unwrap();
        let live: Vec<u32> = records(&dir).iter().map(|r| r.id).collect();
        assert_eq!(live, [1, 2]);
        assert!(!dir.join("3.json").exists(), "the stale record is removed");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_record_without_a_command_still_reads() {
        let old =
            r#"{"id":1,"pid":4242,"started_us":5,"since":6,"ends":null,"wait":null,"keeps":[]}"#;
        let r: Record = serde_json::from_str(old).unwrap();
        assert_eq!(r.command, None);
        let mut new = record(4242, 5);
        new.command = Some("make test".to_owned());
        let text = serde_json::to_string(&new).unwrap();
        assert!(text.contains(r#""command":"make test""#), "{text}");
        assert_eq!(serde_json::from_str::<Record>(&text).unwrap(), new);
        let none = serde_json::to_string(&record(1, 1)).unwrap();
        assert!(!none.contains("command"), "{none}");
    }
}
