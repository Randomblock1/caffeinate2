//! `LidSleepController`: the explicit sleep, and the lid as the limits see it.
//!
//! macOS sleeps a Mac when its lid closes, not while it is closed: clearing the setting with the
//! lid already closed leaves only idle sleep, so any program's idle-sleep assertion keeps the
//! closed Mac awake, in a bag say. So when lid-closed mode that this run entered ends with the
//! lid closed, the daemon sleeps the Mac itself, as macOS would have had the lid closed then
//! (INV-10):
//! - The ownership machine says when: a confirmed clear that leaves a confirmed set because no
//!   hold wants it, while running (`Disabling::Clear { lid: true }`). The sleep (F7) comes 2 s
//!   after that clear, so that a hold arriving right after, such as a client reconnecting, comes
//!   first; a hold turning Active cancels it.
//! - F7 reads the lid once more and sleeps only if it is closed, closing it sleeps the Mac
//!   (`AppleClamshellCausesSleep`, false on an external display), and the setting is still a
//!   settled 0 with no hold Active. A lid that cannot be read (`Lid::Unknown`) never sleeps it.
//!
//! The lid itself comes from the clamshell notification (DEV and tests re-read their fake each
//! tick), and the limits use it to tell a Mac in use from one in a bag (§4.2, `limits`). Until
//! the first read it is `Unknown`.

use super::step::Mono;
use caffeinate2_sys::system::Lid;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct LidSleepController {
    /// F7 is due then.
    pub(super) due: Option<Mono>,
    /// The latest lid read.
    pub(super) lid: Lid,
    /// When the power source last changed between AC and battery.
    pub(super) ac_changed_at: Option<Mono>,
}

impl LidSleepController {
    pub(super) const fn new() -> LidSleepController {
        LidSleepController {
            due: None,
            lid: Lid::Unknown,
            ac_changed_at: None,
        }
    }

    /// Lid-closed mode ended with a confirmed clear: F7 at `at`.
    pub(super) fn arm(&mut self, at: Mono) {
        self.due = Some(at);
    }

    pub(super) fn cancel(&mut self) {
        self.due = None;
    }

    /// F7 came due: consumed.
    pub(super) fn take_due(&mut self, now: Mono) -> bool {
        if self.due.is_some_and(|t| t <= now) {
            self.due = None;
            true
        } else {
            false
        }
    }

    /// The lid read F7 asked for sleeps the Mac: closed, and closing it sleeps the Mac. An
    /// unknown lid keeps the Mac as it is.
    pub(super) const fn sleeps(lid: Lid) -> bool {
        matches!(lid, Lid::Closed { causes_sleep: true })
    }
}
