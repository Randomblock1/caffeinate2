//! `HoldRegistry`: the connections and the holds each one carries. A connection is admitted at
//! accept and may then send any number of requests; its holds live until it releases them, the
//! daemon ends them, or the connection closes, which releases every hold left on it. Holds are
//! named by the client (`HoldId`, unique on its connection) and numbered by the daemon (`id`,
//! unique in a run) for status and the log.

use std::collections::BTreeMap;

use super::step::{ConnId, Effect, Mono};
use caffeinate2_ipc::proto::{End, HoldId, Limit, Message, Status};
use caffeinate2_sys::system::Level;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum HoldState {
    Active,
    Paused { reason: Limit, since: Mono },
}

/// The last `State` sent for a hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum Told {
    Active,
    Paused(Limit),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct Hold {
    pub(super) id: u64,
    pub(super) uid: u32,
    pub(super) client_pid: i32,
    pub(super) pid: Option<i32>,
    pub(super) name: String,
    /// The spec's `program` (an App Watcher hold's key), reported back in STATUS.
    pub(super) program: Option<String>,
    pub(super) since_wall: u64,
    pub(super) deadline: Option<Mono>,
    pub(super) deadline_wall: Option<u64>,
    pub(super) floor: u8,
    pub(super) thermal: bool,
    pub(super) resume: bool,
    pub(super) state: HoldState,
    pub(super) told: Option<Told>,
}

/// An admitted connection.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct Conn {
    pub(super) uid: u32,
    /// `LOCAL_PEERPID` at accept; 0 when unreadable.
    pub(super) client_pid: i32,
    pub(super) accepted: Mono,
    /// A request came; before it, the connection is refused after `request_timeout`.
    pub(super) requested: bool,
    /// Subscribed to status: the last status sent, so only changes are pushed.
    pub(super) subscribed: Option<Status>,
    pub(super) holds: BTreeMap<HoldId, Hold>,
}

/// Every connection and its holds.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct HoldRegistry {
    pub(super) conns: BTreeMap<ConnId, Conn>,
    /// The next hold's `id`.
    pub(super) next_id: u64,
}

impl HoldRegistry {
    pub(super) const fn new() -> HoldRegistry {
        HoldRegistry {
            conns: BTreeMap::new(),
            next_id: 1,
        }
    }

    /// Every hold, with its address.
    pub(super) fn holds(&self) -> impl Iterator<Item = (ConnId, HoldId, &Hold)> {
        self.conns
            .iter()
            .flat_map(|(&c, conn)| conn.holds.iter().map(move |(&h, hold)| (c, h, hold)))
    }

    pub(super) fn hold_count(&self) -> usize {
        self.conns.values().map(|c| c.holds.len()).sum()
    }

    /// Some hold is Active: sleep must be disabled.
    pub(super) fn want(&self) -> bool {
        self.holds().any(|(_, _, h)| h.state == HoldState::Active)
    }

    pub(super) fn get_mut(&mut self, conn: ConnId, hold: HoldId) -> Option<&mut Hold> {
        self.conns.get_mut(&conn)?.holds.get_mut(&hold)
    }

    /// The addresses of the holds `which` picks.
    pub(super) fn select(&self, which: impl Fn(&Hold) -> bool) -> Vec<(ConnId, HoldId)> {
        self.holds()
            .filter(|(_, _, h)| which(h))
            .map(|(c, h, _)| (c, h))
            .collect()
    }

    /// Ends a hold the daemon ends: one `Ended`, then nothing more about it (INV-6). The
    /// connection stays open for its other holds.
    pub(super) fn end(
        &mut self,
        conn: ConnId,
        hold: HoldId,
        end: &End,
        reason: &str,
        fx: &mut Vec<Effect>,
    ) {
        if let Some(h) = self
            .conns
            .get_mut(&conn)
            .and_then(|c| c.holds.remove(&hold))
        {
            fx.push(Effect::Send(
                conn,
                Message::Ended {
                    hold,
                    reason: end.clone(),
                },
            ));
            fx.push(Effect::Log(
                Level::Info,
                format!("hold {} ended reason={reason}", h.id),
            ));
        }
    }

    pub(super) fn end_where(
        &mut self,
        which: impl Fn(&Hold) -> bool,
        end: &End,
        reason: &str,
        fx: &mut Vec<Effect>,
    ) {
        for (c, h) in self.select(which) {
            self.end(c, h, end, reason, fx);
        }
    }

    /// Drops a connection and every hold on it, without telling it (it is gone, or is being
    /// refused), and closes it.
    pub(super) fn drop_conn(&mut self, conn: ConnId, reason: &str, fx: &mut Vec<Effect>) {
        if let Some(c) = self.conns.remove(&conn) {
            for h in c.holds.values() {
                fx.push(Effect::Log(
                    Level::Info,
                    format!("hold {} ended reason={reason}", h.id),
                ));
            }
            fx.push(Effect::Close(conn));
        }
    }
}
