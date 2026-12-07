//! `OwnershipFsm`: who owns `SleepDisabled`, as one [`SleepOwnership`] state instead of the old
//! flags (`owned`, `unsettled`, `fresh`, the clear retry) and the seven-row reconcile cascade.
//!
//! "Ours" means the ownership record is on disk because of this daemon (or of an earlier run of
//! it), so the setting must be cleared and the record removed once no hold wants it. The states:
//!
//! - `Unowned`: no record of ours. With `real = On` the setting is foreign (`pmset disablesleep 1`
//!   or another tool): Active holds ride on it and nothing is written. A record whose removal
//!   failed is retried at `remove_retry`.
//! - `Enabling(Read → Record → Set)`: taking ownership. `Read` reads the setting right before the
//!   record is written, so a `pmset disablesleep 1` typed since the last poll is seen and left
//!   alone (INV-3); a 1 there makes the setting foreign instead. `Record` writes the record,
//!   `Set` sets the setting and reads it back.
//! - `Active`: ours, confirmed set by our own write.
//! - `Disabling(Clear → Remove)`: giving it back. `Clear` writes 0 (retried every 5 s on failure)
//!   and `Remove` removes the record once the clear is confirmed. `lid` says whether the clear
//!   ends lid-closed mode that this run really entered (a confirmed set), so that the Mac may be
//!   slept if its lid is closed (§4.1: a failed set, a terminate, an override or the startup clear
//!   never sleep it).
//! - `Recovering{until, lid}`: started with a record that says `set` (or cannot be read) and the
//!   setting on or unread: the grace period for clients to reconnect before the clear. `lid`
//!   says the record really said `set`, so the clear may sleep a closed Mac.
//!
//! A record that says `cleared` (our clear was confirmed, its removal failed) is not ours to act
//! on: a 1 found with it is the user's. It is only removed, as a failed removal is retried
//! (`record`).
//!
//! Writes. Every owned state other than `Active` writes the setting before it becomes `Active` or
//! gives the record up: a `SetSleep` that reported `Err` may still land later (powerd applies
//! writes in call order, so before our next write), and a record found at startup may stand for
//! such a write from a crashed run, so a read proves nothing until our next write is confirmed.
//! That is what the old `unsettled` flag tracked. For the same reason a read of 0 is an override
//! only in `Active`, and in `Unowned` with the setting foreign; anywhere else it only updates
//! `real`.
//!
//! The machine emits at most one fallible operation per step, for the state it is in, and only
//! when nothing is pending: [`OwnershipFsm::reconcile`] moves between states, then returns the
//! operation the state needs. Results come back through [`OwnershipFsm::observed`] and
//! [`OwnershipFsm::done`].

use std::time::Duration;

use super::record::Record;
use super::step::{Mono, Op};

/// The last known `SleepDisabled` value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum Real {
    Off,
    On,
    /// After a failed `SetSleep`, or a failed read at startup.
    Unknown,
}

impl Real {
    pub(super) fn of(v: bool) -> Real {
        if v { Real::On } else { Real::Off }
    }
}

/// Who owns `SleepDisabled` (module docs).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum SleepOwnership {
    Unowned,
    Enabling(Enabling),
    Active,
    Disabling(Disabling),
    Recovering { until: Mono, lid: bool },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum Enabling {
    /// Read the setting; 0 goes on to `Record`, 1 is foreign.
    Read,
    /// Write the record.
    Record,
    /// Set the setting, with read-back.
    Set,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum Disabling {
    /// Write 0, now or at `retry_at`; then the explicit sleep if `lid`.
    Clear { lid: bool, retry_at: Option<Mono> },
    /// Remove the record.
    Remove,
}

/// What a read means for the holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Seen {
    Nothing,
    /// The setting was cleared outside caffeinate2 while holds relied on it: every hold ends.
    Override,
    /// The read failed with this code.
    Failed(u32),
}

/// What a write's result means for the holds and the log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Written {
    Nothing,
    /// `SetSleep(true)` confirmed.
    Enabled,
    /// `SetSleep(false)` confirmed; `lid`: lid-closed mode ended (module docs).
    Cleared {
        lid: bool,
    },
    /// The record is gone.
    Released,
    RecordWriteFailed(u32),
    SetFailed(u32),
    ClearFailed(u32),
    RecordRemoveFailed(u32),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct OwnershipFsm {
    pub(super) own: SleepOwnership,
    pub(super) real: Real,
    /// The latest read of the setting succeeded.
    pub(super) last_read_ok: bool,
    /// A record left by a failed removal is removed again then, once no hold wants it.
    pub(super) remove_retry: Option<Mono>,
}

impl OwnershipFsm {
    /// Before `Startup`.
    pub(super) const fn new() -> OwnershipFsm {
        OwnershipFsm {
            own: SleepOwnership::Unowned,
            real: Real::Unknown,
            last_read_ok: false,
            remove_retry: None,
        }
    }

    /// Startup normalisation:
    /// - No record is `Unowned`.
    /// - A `cleared` record is `Unowned`, with the record to remove at once: our last clear was
    ///   confirmed, so a 1 now is the user's.
    /// - A `set` (or unreadable) record with the setting off is cleared once more (a late write
    ///   of a crashed run may be in flight) and removed.
    /// - With the setting on or unread, clients get the grace period to reconnect first.
    ///
    /// The boot a `set` names does not change this: a crash, then a reboot, leaves a 1 of ours
    /// that `SleepDisabled` keeps, and a record from an earlier boot is this boot's too once a
    /// client reconnects during the grace, as `Recovering` sets without writing it again.
    pub(super) fn startup(
        &mut self,
        record: Record,
        real: Result<bool, u32>,
        now: Mono,
        grace: Duration,
    ) {
        self.real = real.map_or(Real::Unknown, Real::of);
        self.last_read_ok = real.is_ok();
        self.own = match (record, self.real) {
            (Record::Absent, _) => SleepOwnership::Unowned,
            (Record::Cleared, _) => {
                self.remove_retry = Some(now);
                SleepOwnership::Unowned
            }
            (Record::Set { .. } | Record::Unreadable, Real::Off) => {
                SleepOwnership::Disabling(Disabling::Clear {
                    lid: false,
                    retry_at: None,
                })
            }
            (Record::Set { .. } | Record::Unreadable, Real::On | Real::Unknown) => {
                SleepOwnership::Recovering {
                    until: now + grace,
                    lid: matches!(record, Record::Set { .. }),
                }
            }
        };
    }

    /// The record is on disk because of us.
    pub(super) const fn owned(&self) -> bool {
        !matches!(
            self.own,
            SleepOwnership::Unowned | SleepOwnership::Enabling(Enabling::Read | Enabling::Record)
        )
    }

    /// Active holds may be told `active`: the setting is on and nothing of ours is about to
    /// change it.
    pub(super) fn holds_ride(&self) -> bool {
        self.real == Real::On
            && matches!(self.own, SleepOwnership::Active | SleepOwnership::Unowned)
    }

    /// The explicit sleep may follow: the setting is a confirmed 0 and nothing is ours.
    pub(super) fn settled_off(&self) -> bool {
        self.real == Real::Off && self.own == SleepOwnership::Unowned
    }

    /// The record removal retry, when it can run: R1 and R3 come first while a hold wants sleep
    /// disabled.
    pub(super) fn remove_retry(&self, want: bool) -> Option<Mono> {
        self.remove_retry
            .filter(|_| !want && self.own == SleepOwnership::Unowned)
    }

    /// When a timer of the machine is due: the grace end, a clear retry, a removal retry.
    pub(super) fn wake_at(&self, want: bool) -> Option<Mono> {
        match self.own {
            SleepOwnership::Recovering { until, .. } => Some(until),
            SleepOwnership::Disabling(Disabling::Clear { retry_at, .. }) => retry_at,
            _ => self.remove_retry(want),
        }
    }

    /// Moves to the state that `want` (some hold is Active) and `stopping` call for, then returns
    /// the operation that state needs now, if any. Called only while nothing is pending.
    pub(super) fn reconcile(&mut self, want: bool, stopping: bool, now: Mono) -> Option<Op> {
        let want = want && !stopping;
        let real = self.real;
        self.own = match self.own {
            SleepOwnership::Unowned if want && real == Real::Off && self.last_read_ok => {
                SleepOwnership::Enabling(Enabling::Read)
            }
            SleepOwnership::Unowned if self.remove_retry(want).is_some_and(|t| t <= now) => {
                SleepOwnership::Disabling(Disabling::Remove)
            }
            SleepOwnership::Enabling(Enabling::Read | Enabling::Record) if !want => {
                SleepOwnership::Unowned
            }
            // The record is written but the setting is not; one write of 0 is the cheap barrier.
            SleepOwnership::Enabling(Enabling::Set) if !want => {
                SleepOwnership::Disabling(Disabling::Clear {
                    lid: false,
                    retry_at: None,
                })
            }
            SleepOwnership::Active if !want => SleepOwnership::Disabling(Disabling::Clear {
                lid: !stopping,
                retry_at: None,
            }),
            SleepOwnership::Disabling(_) | SleepOwnership::Recovering { .. } if want => {
                SleepOwnership::Enabling(Enabling::Set)
            }
            SleepOwnership::Recovering { until, lid } if stopping || now >= until => {
                SleepOwnership::Disabling(Disabling::Clear {
                    lid: lid && !stopping && real == Real::On,
                    retry_at: None,
                })
            }
            other => other,
        };
        match self.own {
            SleepOwnership::Enabling(Enabling::Read) => Some(Op::ReadSetting),
            SleepOwnership::Enabling(Enabling::Record) => Some(Op::WriteRecord),
            SleepOwnership::Enabling(Enabling::Set) => Some(Op::SetSleep(true)),
            SleepOwnership::Disabling(Disabling::Clear { retry_at, .. })
                if retry_at.is_none_or(|t| t <= now) =>
            {
                Some(Op::SetSleep(false))
            }
            SleepOwnership::Disabling(Disabling::Remove) => Some(Op::RemoveRecord),
            _ => None,
        }
    }

    /// A read of the setting: `ReadSetting`'s result, a pre-read or a poll.
    pub(super) fn observed(&mut self, r: Result<bool, u32>) -> Seen {
        let v = match r {
            Ok(v) => v,
            Err(code) => {
                self.last_read_ok = false;
                if self.own == SleepOwnership::Enabling(Enabling::Read) {
                    self.own = SleepOwnership::Unowned;
                }
                return Seen::Failed(code);
            }
        };
        self.last_read_ok = true;
        let was = std::mem::replace(&mut self.real, Real::of(v));
        match self.own {
            SleepOwnership::Enabling(Enabling::Read) => {
                self.own = if v {
                    SleepOwnership::Unowned
                } else {
                    SleepOwnership::Enabling(Enabling::Record)
                };
                Seen::Nothing
            }
            // Our set was confirmed, so this 0 is someone else's.
            SleepOwnership::Active if !v => {
                self.own = SleepOwnership::Disabling(Disabling::Remove);
                Seen::Override
            }
            SleepOwnership::Unowned if was == Real::On && !v => Seen::Override,
            _ => Seen::Nothing,
        }
    }

    /// The result of `WriteRecord`, `SetSleep` or `RemoveRecord`.
    pub(super) fn done(
        &mut self,
        op: Op,
        result: Result<(), u32>,
        now: Mono,
        retry: Duration,
    ) -> Written {
        let lid = matches!(
            self.own,
            SleepOwnership::Disabling(Disabling::Clear { lid: true, .. })
        );
        match (op, result) {
            (Op::WriteRecord, Ok(())) => {
                self.own = SleepOwnership::Enabling(Enabling::Set);
                self.remove_retry = None;
                Written::Nothing
            }
            (Op::WriteRecord, Err(code)) => {
                self.own = SleepOwnership::Unowned;
                Written::RecordWriteFailed(code)
            }
            (Op::SetSleep(true), Ok(())) => {
                self.real = Real::On;
                self.own = SleepOwnership::Active;
                Written::Enabled
            }
            (Op::SetSleep(true), Err(code)) => {
                self.real = Real::Unknown;
                self.own = SleepOwnership::Disabling(Disabling::Clear {
                    lid: false,
                    retry_at: None,
                });
                Written::SetFailed(code)
            }
            (Op::SetSleep(false), Ok(())) => {
                self.real = Real::Off;
                self.own = SleepOwnership::Disabling(Disabling::Remove);
                Written::Cleared { lid }
            }
            (Op::SetSleep(false), Err(code)) => {
                self.real = Real::Unknown;
                self.own = SleepOwnership::Disabling(Disabling::Clear {
                    lid,
                    retry_at: Some(now + retry),
                });
                Written::ClearFailed(code)
            }
            (Op::RemoveRecord, Ok(())) => {
                self.own = SleepOwnership::Unowned;
                self.remove_retry = None;
                Written::Released
            }
            (Op::RemoveRecord, Err(code)) => {
                self.own = SleepOwnership::Unowned;
                self.remove_retry = Some(now + retry);
                Written::RecordRemoveFailed(code)
            }
            (Op::ReadSetting | Op::ReadPower | Op::ReadLid | Op::Sleep, _) => Written::Nothing,
        }
    }

    /// `Terminate`: the stop tries the clear once more now instead of at its retry time.
    pub(super) fn terminate(&mut self) {
        if let SleepOwnership::Disabling(Disabling::Clear { retry_at, .. }) = &mut self.own {
            *retry_at = None;
        }
    }
}
