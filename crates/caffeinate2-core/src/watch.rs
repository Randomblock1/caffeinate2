//! `caffeinate2_core::watch`: App Watcher's policy, the one judgement the menu bar app (which
//! programs get a Lid-Closed Mode hold) and `caff status` (why an assertion is not in Lid-Closed
//! Mode) share, so the two cannot disagree.

use caffeinate2_sys::kind::Kind;
use caffeinate2_sys::system::{Power, ThermalLevel};

use crate::attribution::ProgramKey;
use crate::settings::{Config, IgnoreRule, LidClosedLimits, Until};

/// The kinds App Watcher acts on: idle, display and system sleep.
pub const QUALIFYING: [Kind; 3] = [
    Kind::IdleSystemSleep,
    Kind::IdleDisplaySleep,
    Kind::SystemSleep,
];

/// Whether App Watcher acts on an assertion of `kind`.
#[must_use]
pub fn qualifies(kind: Option<Kind>) -> bool {
    kind.is_some_and(|k| QUALIFYING.contains(&k))
}

/// Why a program's assertion is not in Lid-Closed Mode, in the order they are checked: the first
/// that applies is the reason. `Ord` follows that order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Reason {
    /// Not idle, display or system sleep; other kinds never get Lid-Closed Mode.
    Kind,
    /// A system program, which App Watcher leaves alone.
    System,
    /// App Watcher is off: no menu bar running, or `watch.enabled` is false.
    WatcherOff,
    /// An applying `[[watch.ignore]]` rule (or the menu's This Time).
    Ignored,
    /// The helper is not usable.
    Helper,
    /// On battery at or below a non-zero floor.
    Battery,
    /// `sleeping` pressure with `sleep_when_hot` on.
    Thermal,
    /// Nothing explains it (a hold may be on its way).
    Unknown,
}

impl Reason {
    /// The `caff status --json` value.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Reason::Kind => "kind",
            Reason::System => "system",
            Reason::WatcherOff => "watcher_off",
            Reason::Ignored => "ignored",
            Reason::Helper => "helper",
            Reason::Battery => "battery",
            Reason::Thermal => "thermal",
            Reason::Unknown => "unknown",
        }
    }
}

/// The settings App Watcher reads.
#[derive(Debug, Clone, Copy)]
pub struct Policy<'a> {
    /// A menu bar is running with `watch.enabled` on.
    pub enabled: bool,
    pub ignore: &'a [IgnoreRule],
}

impl<'a> Policy<'a> {
    /// The policy of `config` with a menu bar running.
    #[must_use]
    pub fn of(config: &'a Config) -> Policy<'a> {
        Policy {
            enabled: config.watch.enabled,
            ignore: &config.ignore,
        }
    }

    /// The strongest rule for `key` that applies at `now_unix`: `always` before the latest
    /// `until`.
    #[must_use]
    pub fn rule_for(&self, key: &ProgramKey, now_unix: i64) -> Option<&'a IgnoreRule> {
        self.ignore
            .iter()
            .filter(|r| r.program == *key && r.applies(now_unix))
            .max_by_key(|r| match r.until {
                Until::Always => i64::MAX,
                Until::At(t) => t,
            })
    }

    /// Whether App Watcher holds Lid-Closed Mode for a program: `Ok`, or the first of `Kind`,
    /// `System`, `WatcherOff` and `Ignored` that applies. `qualifying`: it holds a
    /// [`QUALIFYING`] kind; `ignored_this_time`: the menu's This Time.
    ///
    /// # Errors
    /// The reason it does not.
    pub fn eligible(
        &self,
        key: &ProgramKey,
        qualifying: bool,
        system: bool,
        ignored_this_time: bool,
        now_unix: i64,
    ) -> Result<(), Reason> {
        if !qualifying {
            Err(Reason::Kind)
        } else if system {
            Err(Reason::System)
        } else if !self.enabled {
            Err(Reason::WatcherOff)
        } else if ignored_this_time || self.rule_for(key, now_unix).is_some() {
            Err(Reason::Ignored)
        } else {
            Ok(())
        }
    }
}

/// What stops any Lid-Closed Mode hold right now, if anything: the helper, then the battery
/// floor, then the heat rule.
#[must_use]
pub fn blocked(
    helper_usable: bool,
    power: Option<Power>,
    thermal: Option<ThermalLevel>,
    limits: LidClosedLimits,
) -> Option<Reason> {
    let floor = limits.battery_floor.percent_or_zero();
    let low_battery = power
        .is_some_and(|p| !p.on_ac && floor > 0 && p.battery_percent.is_some_and(|b| b <= floor));
    if !helper_usable {
        Some(Reason::Helper)
    } else if low_battery {
        Some(Reason::Battery)
    } else if limits.sleep_when_hot && thermal == Some(ThermalLevel::Sleeping) {
        Some(Reason::Thermal)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::Floor;

    fn rule(program: &str, until: Until) -> IgnoreRule {
        IgnoreRule {
            program: ProgramKey::parse(program).expect("key"),
            name: None,
            until,
        }
    }

    #[test]
    fn eligibility_reasons_come_in_order() {
        let rules = [rule("cmd:make", Until::Always)];
        let on = Policy {
            enabled: true,
            ignore: &rules,
        };
        let off = Policy {
            enabled: false,
            ignore: &rules,
        };
        let make = ProgramKey::cmd("make");
        let claude = ProgramKey::cmd("claude");
        // Every reason true at once: the first wins.
        assert_eq!(off.eligible(&make, false, true, true, 0), Err(Reason::Kind));
        assert_eq!(
            off.eligible(&make, true, true, true, 0),
            Err(Reason::System)
        );
        assert_eq!(
            off.eligible(&make, true, false, true, 0),
            Err(Reason::WatcherOff)
        );
        assert_eq!(
            on.eligible(&make, true, false, false, 0),
            Err(Reason::Ignored)
        );
        assert_eq!(
            on.eligible(&claude, true, false, true, 0),
            Err(Reason::Ignored)
        );
        assert_eq!(on.eligible(&claude, true, false, false, 0), Ok(()));
    }

    #[test]
    fn the_strongest_applying_rule_wins() {
        let rules = [
            rule("cmd:make", Until::At(100)),
            rule("cmd:make", Until::At(50)),
            rule("cmd:claude", Until::At(10)),
        ];
        let p = Policy {
            enabled: true,
            ignore: &rules,
        };
        assert_eq!(
            p.rule_for(&ProgramKey::cmd("make"), 0).map(|r| r.until),
            Some(Until::At(100))
        );
        assert_eq!(p.rule_for(&ProgramKey::cmd("claude"), 10), None, "expired");
    }

    #[test]
    fn limits_block_in_order() {
        let limits = LidClosedLimits {
            battery_floor: Floor::Percent(20),
            sleep_when_hot: true,
            resume: false,
        };
        let low = Some(Power {
            battery_percent: Some(20),
            on_ac: false,
        });
        let hot = Some(ThermalLevel::Sleeping);
        assert_eq!(blocked(false, low, hot, limits), Some(Reason::Helper));
        assert_eq!(blocked(true, low, hot, limits), Some(Reason::Battery));
        assert_eq!(blocked(true, None, hot, limits), Some(Reason::Thermal));
        let charging = Some(Power {
            battery_percent: Some(5),
            on_ac: true,
        });
        assert_eq!(blocked(true, charging, None, limits), None);
        let off = LidClosedLimits {
            battery_floor: Floor::Off,
            sleep_when_hot: false,
            ..limits
        };
        assert_eq!(blocked(true, low, hot, off), None);
        assert!(qualifies(Some(Kind::SystemSleep)));
        assert!(!qualifies(Some(Kind::DiskIdle)) && !qualifies(None));
    }
}
