//! `caff`'s keep-awakes outside the tray: Lid-Closed Mode holds the helper reports for `caff -e`
//! runs, and detached sessions from the sessions directory, merged into one row each.

use caffeinate2_core::sessions::Record;
use caffeinate2_ipc::proto::StatusHold;

/// One keep-awake of `caff`'s, shown under Also Keeping Awake.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Other {
    /// The command it runs, or how it was started.
    pub name: String,
    pub pid: i32,
    /// When it ends by itself, Unix seconds.
    pub ends: Option<i64>,
    /// The helper holds it in Lid-Closed Mode.
    pub lid_closed: bool,
    /// Its detached session, which Stop Session signals.
    pub session: Option<Record>,
}

/// The rows for the helper's `holds` and the live session `records`: every session, with Lid-Closed
/// Mode when its process holds, then each remaining hold of this user's that is not the tray's own
/// (`me`). Holds of other users and of the tray are left out.
#[must_use]
pub fn others(holds: &[StatusHold], records: Vec<Record>, me: i32, uid: u32) -> Vec<Other> {
    let theirs: Vec<&StatusHold> = holds
        .iter()
        .filter(|h| h.uid == uid && h.client_pid != me)
        .collect();
    let mut out: Vec<Other> = records
        .into_iter()
        .map(|r| {
            let hold = theirs.iter().find(|h| h.client_pid == r.pid);
            Other {
                name: r
                    .command
                    .clone()
                    .unwrap_or_else(|| format!("caff session {}", r.id)),
                pid: r.pid,
                ends: r.ends.or_else(|| {
                    hold.and_then(|h| h.deadline)
                        .and_then(|d| i64::try_from(d).ok())
                }),
                lid_closed: hold.is_some(),
                session: Some(r),
            }
        })
        .collect();
    for h in theirs {
        if out.iter().any(|o| o.pid == h.client_pid) {
            continue;
        }
        out.push(Other {
            name: h.name.strip_prefix("caff: ").unwrap_or(&h.name).to_owned(),
            pid: h.client_pid,
            ends: h.deadline.and_then(|d| i64::try_from(d).ok()),
            lid_closed: true,
            session: None,
        });
    }
    out
}
