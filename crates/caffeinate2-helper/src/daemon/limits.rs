//! The per-hold safety limits L as pure functions used by `step`: the battery floor, the heat
//! rule, the minimum pause before resuming, and the admission of a new hold. The limits'
//! constants are `Config::default()`'s and the hold defaults (`proto::HoldSpec`).
//!
//! A thermal pause resumes only once the Mac is cool *and* someone is evidently using it: the lid
//! is open (or there is no lid), or the power source changed between AC and battery since the
//! pause. Never on time or temperature alone. A Mac paused for heat in a bag sleeps, and a
//! `DarkWake` (Power Nap, a maintenance wake) there reads `nominal`; resuming on that would
//! disable sleep again in the bag (§4.2). A closed lid on an external display is not evidence
//! either: the Mac can dark-wake there too.
//!
//! This is the conservative form of "a full wake, the lid open, or an AC transition": the helper
//! has no verified full-wake signal. `IOPMrootDomain`'s `System Capabilities` (graphics bit
//! `kIOPMSystemCapabilityGraphics` clear in a dark wake) is the candidate, readable without
//! root, but no dark wake has been observed with it on hardware yet; until one is, the lid and
//! the power source are the only evidence. A battery pause resumes on AC, or still on battery once
//! the charge is back [`BATTERY_RESUME_MARGIN`] points above the floor; either way the battery is
//! no longer the risk the floor guards against. A lid that cannot be read is not open: a failed
//! re-read after a clamshell message in a bag must not count as the lid opening.

use std::time::Duration;

use super::registry::{Hold, HoldState};
use super::step::{Mono, Power};
use caffeinate2_ipc::proto::{BATTERY_RESUME_MARGIN, Limit};
use caffeinate2_sys::system::ThermalLevel;

/// What L does to one hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LimitAction {
    Keep,
    Pause(Limit),
    Resume,
    End(Limit),
}

/// What the limits read besides the hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Env {
    pub(super) power: Power,
    pub(super) thermal: ThermalLevel,
    /// The lid is open, or there is no lid. A lid closed on an external display is not open, and
    /// neither is one that cannot be read.
    pub(super) lid_open: bool,
    /// When the power source last changed between AC and battery.
    pub(super) ac_changed_at: Option<Mono>,
}

/// `low(h)`: a floor is set and the battery, not on AC, is at or below it. An unknown reading
/// never trips it.
fn low(h: &Hold, power: Power) -> bool {
    h.floor > 0 && matches!(power, Power::Battery { pct, on_ac: false } if pct <= h.floor)
}

/// `hot(h)`: the heat rule is on and the pressure is `sleeping`.
fn hot(h: &Hold, thermal: ThermalLevel) -> bool {
    h.thermal && thermal == ThermalLevel::Sleeping
}

/// `ac`: on AC, or no internal battery. An unknown reading is neither.
fn on_ac(power: Power) -> bool {
    matches!(power, Power::Absent | Power::Battery { on_ac: true, .. })
}

/// `recovered(h)`: still on battery, but back at least [`BATTERY_RESUME_MARGIN`] points above the
/// floor. An unknown reading never counts.
fn recovered(h: &Hold, power: Power) -> bool {
    h.floor > 0
        && matches!(power, Power::Battery { pct, on_ac: false }
            if u16::from(pct) >= u16::from(h.floor) + u16::from(BATTERY_RESUME_MARGIN))
}

/// What L does to `h`: the first rule that matches, battery before heat.
pub(super) fn limit_action(h: &Hold, env: Env, now: Mono, min_pause: Duration) -> LimitAction {
    let (low, hot) = (low(h, env.power), hot(h, env.thermal));
    match h.state {
        HoldState::Active => match (low, hot) {
            (true, _) if h.resume => LimitAction::Pause(Limit::Battery),
            (true, _) => LimitAction::End(Limit::Battery),
            (false, true) if h.resume => LimitAction::Pause(Limit::Thermal),
            (false, true) => LimitAction::End(Limit::Thermal),
            (false, false) => LimitAction::Keep,
        },
        HoldState::Paused { reason, since } => {
            let cleared = match reason {
                Limit::Battery => (on_ac(env.power) || recovered(h, env.power)) && !hot,
                Limit::Thermal => {
                    !hot && !low && (env.lid_open || env.ac_changed_at.is_some_and(|t| t >= since))
                }
            };
            if now.since(since) >= min_pause && cleared {
                LimitAction::Resume
            } else {
                LimitAction::Keep
            }
        }
    }
}

/// The admission of a hold, evaluated as if it were already Active: the state it starts in,
/// or the limit that refuses it.
pub(super) fn admission(h: &Hold, env: Env, now: Mono) -> Result<HoldState, Limit> {
    let active = Hold {
        state: HoldState::Active,
        ..h.clone()
    };
    match limit_action(&active, env, now, Duration::ZERO) {
        LimitAction::Pause(reason) => Ok(HoldState::Paused { reason, since: now }),
        LimitAction::End(limit) => Err(limit),
        LimitAction::Keep | LimitAction::Resume => Ok(HoldState::Active),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{Env, LimitAction, admission, limit_action};
    use crate::daemon::registry::{Hold, HoldState};
    use crate::daemon::step::{Mono, Power};
    use caffeinate2_ipc::proto::Limit;
    use caffeinate2_sys::system::ThermalLevel::{self, Nominal, Sleeping, Trapping};

    const MIN_PAUSE: Duration = Duration::from_secs(60);
    const BATTERY_14: Power = Power::Battery {
        pct: 14,
        on_ac: false,
    };
    const AC_80: Power = Power::Battery {
        pct: 80,
        on_ac: true,
    };
    const BATTERY_80: Power = Power::Battery {
        pct: 80,
        on_ac: false,
    };

    fn hold(floor: u8, thermal: bool, resume: bool, state: HoldState) -> Hold {
        Hold {
            id: 1,
            uid: 501,
            client_pid: 100,
            pid: None,
            name: "t".to_owned(),
            program: None,
            since_wall: 0,
            deadline: None,
            deadline_wall: None,
            floor,
            thermal,
            resume,
            state,
            told: None,
        }
    }

    fn mono(s: u64) -> Mono {
        Mono(Duration::from_secs(s))
    }

    /// The lid open, no power change.
    fn env(power: Power, thermal: ThermalLevel) -> Env {
        Env {
            power,
            thermal,
            lid_open: true,
            ac_changed_at: None,
        }
    }

    fn act(h: &Hold, power: Power, thermal: ThermalLevel, now: u64) -> LimitAction {
        limit_action(h, env(power, thermal), mono(now), MIN_PAUSE)
    }

    fn paused(reason: Limit, since: u64) -> HoldState {
        HoldState::Paused {
            reason,
            since: mono(since),
        }
    }

    // Active, low(h) ∧ resume → Paused{battery, since: now}.
    #[test]
    fn sec6_3_active_low_resume_pauses_battery() {
        let h = hold(15, true, true, HoldState::Active);
        assert_eq!(
            act(&h, BATTERY_14, Nominal, 0),
            LimitAction::Pause(Limit::Battery)
        );
        // Battery before thermal: the first match wins.
        assert_eq!(
            act(&h, BATTERY_14, Sleeping, 0),
            LimitAction::Pause(Limit::Battery)
        );
    }

    // Active, low(h) ∧ ¬resume → END battery. low needs floor > 0, battery not on AC, pct ≤ floor.
    #[test]
    fn sec6_3_active_low_no_resume_ends_battery() {
        let h = hold(15, true, false, HoldState::Active);
        assert_eq!(
            act(&h, BATTERY_14, Nominal, 0),
            LimitAction::End(Limit::Battery)
        );
        let at_floor = Power::Battery {
            pct: 15,
            on_ac: false,
        };
        assert_eq!(
            act(&h, at_floor, Nominal, 0),
            LimitAction::End(Limit::Battery)
        );
        let above = Power::Battery {
            pct: 16,
            on_ac: false,
        };
        assert_eq!(act(&h, above, Nominal, 0), LimitAction::Keep);
        let charging = Power::Battery {
            pct: 1,
            on_ac: true,
        };
        assert_eq!(act(&h, charging, Nominal, 0), LimitAction::Keep);
        let no_floor = hold(0, true, false, HoldState::Active);
        let empty = Power::Battery {
            pct: 0,
            on_ac: false,
        };
        assert_eq!(act(&no_floor, empty, Nominal, 0), LimitAction::Keep);
    }

    // Active, hot(h) ∧ resume → Paused{thermal}.
    #[test]
    fn sec6_3_active_hot_resume_pauses_thermal() {
        let h = hold(15, true, true, HoldState::Active);
        assert_eq!(
            act(&h, AC_80, Sleeping, 0),
            LimitAction::Pause(Limit::Thermal)
        );
        assert_eq!(act(&h, AC_80, Trapping, 0), LimitAction::Keep);
    }

    // Active, hot(h) ∧ ¬resume → END thermal; `thermal=0` turns the rule off.
    #[test]
    fn sec6_3_active_hot_no_resume_ends_thermal() {
        let h = hold(15, true, false, HoldState::Active);
        assert_eq!(
            act(&h, AC_80, Sleeping, 0),
            LimitAction::End(Limit::Thermal)
        );
        let off = hold(15, false, false, HoldState::Active);
        assert_eq!(act(&off, AC_80, Sleeping, 0), LimitAction::Keep);
    }

    // Paused{battery}: now − since ≥ 60 s ∧ (ac ∨ recovered(h)) ∧ ¬hot(h) → Active.
    #[test]
    fn sec6_3_paused_battery_resumes_on_ac_after_60s() {
        let h = hold(15, true, true, paused(Limit::Battery, 100));
        assert_eq!(act(&h, AC_80, Nominal, 159), LimitAction::Keep);
        assert_eq!(act(&h, AC_80, Nominal, 160), LimitAction::Resume);
        assert_eq!(act(&h, Power::Absent, Nominal, 160), LimitAction::Resume);
        assert_eq!(act(&h, BATTERY_14, Nominal, 160), LimitAction::Keep);
        assert_eq!(act(&h, AC_80, Sleeping, 160), LimitAction::Keep);
    }

    // Still unplugged, a battery pause resumes once the charge is back BATTERY_RESUME_MARGIN
    // points above the floor (15 + 5 = 20 here), not just above it, so a reading that wobbles
    // around the floor cannot pause and resume over and over. The minimum pause and the heat
    // rule still apply.
    #[test]
    fn paused_battery_resumes_unplugged_once_well_above_the_floor() {
        let on_battery = |pct| Power::Battery { pct, on_ac: false };
        let h = hold(15, true, true, paused(Limit::Battery, 100));
        assert_eq!(act(&h, on_battery(16), Nominal, 160), LimitAction::Keep);
        assert_eq!(act(&h, on_battery(19), Nominal, 160), LimitAction::Keep);
        assert_eq!(act(&h, on_battery(20), Nominal, 160), LimitAction::Resume);
        assert_eq!(act(&h, on_battery(90), Nominal, 160), LimitAction::Resume);
        assert_eq!(act(&h, on_battery(90), Nominal, 159), LimitAction::Keep);
        assert_eq!(act(&h, on_battery(90), Sleeping, 160), LimitAction::Keep);
        // A floor too high to clear by the margin resumes only on AC.
        let high = hold(98, true, true, paused(Limit::Battery, 100));
        assert_eq!(act(&high, on_battery(100), Nominal, 160), LimitAction::Keep);
        assert_eq!(act(&high, AC_80, Nominal, 160), LimitAction::Resume);
        // Once resumed above the margin it stays Active until the floor is reached again.
        let active = hold(15, true, true, HoldState::Active);
        assert_eq!(act(&active, on_battery(16), Nominal, 0), LimitAction::Keep);
        assert_eq!(
            act(&active, on_battery(15), Nominal, 0),
            LimitAction::Pause(Limit::Battery)
        );
    }

    // Paused{thermal}: now − since ≥ 60 s ∧ ¬hot(h) ∧ ¬low(h) → Active.
    #[test]
    fn sec6_3_paused_thermal_resumes_when_cool_after_60s() {
        let h = hold(15, true, true, paused(Limit::Thermal, 100));
        assert_eq!(act(&h, AC_80, Trapping, 159), LimitAction::Keep);
        assert_eq!(act(&h, AC_80, Trapping, 160), LimitAction::Resume);
        assert_eq!(act(&h, AC_80, Sleeping, 160), LimitAction::Keep);
        assert_eq!(act(&h, BATTERY_14, Nominal, 160), LimitAction::Keep);
    }

    // Otherwise unchanged: a paused hold keeps its reason; an unknown power reading neither trips
    // a floor nor resumes a battery pause.
    #[test]
    fn sec6_3_otherwise_unchanged_and_unknown_power() {
        let active = hold(100, true, false, HoldState::Active);
        assert_eq!(act(&active, Power::Unknown, Nominal, 0), LimitAction::Keep);
        let battery = hold(15, true, true, paused(Limit::Battery, 0));
        assert_eq!(
            act(&battery, Power::Unknown, Nominal, 600),
            LimitAction::Keep
        );
        // Paused for battery and now also hot: stays paused for battery.
        assert_eq!(act(&battery, BATTERY_14, Sleeping, 600), LimitAction::Keep);
        let thermal = hold(15, true, true, paused(Limit::Thermal, 0));
        assert_eq!(
            act(&thermal, Power::Unknown, Nominal, 600),
            LimitAction::Resume
        );
    }

    // Admission is evaluated as if the new hold were already Active.
    #[test]
    fn sec6_4_admission_table() {
        let now = mono(7);
        let new = |floor, thermal, resume| hold(floor, thermal, resume, HoldState::Active);
        // low, resume=1 → OK, then STATE paused battery (since = now).
        assert_eq!(
            admission(&new(15, true, true), env(BATTERY_14, Nominal), now),
            Ok(paused(Limit::Battery, 7))
        );
        // low, resume=0 → ERR 3 battery.
        assert_eq!(
            admission(&new(15, true, false), env(BATTERY_14, Nominal), now),
            Err(Limit::Battery)
        );
        // hot, resume=1 → OK, then STATE paused thermal.
        assert_eq!(
            admission(&new(15, true, true), env(AC_80, Sleeping), now),
            Ok(paused(Limit::Thermal, 7))
        );
        // hot, resume=0 → ERR 4 thermal.
        assert_eq!(
            admission(&new(15, true, false), env(AC_80, Sleeping), now),
            Err(Limit::Thermal)
        );
        // otherwise → OK, then STATE active.
        assert_eq!(
            admission(&new(0, false, false), env(BATTERY_14, Sleeping), now),
            Ok(HoldState::Active)
        );
    }

    // §4.2: cool again with the lid closed (a DarkWake in a bag reads `nominal`) is not enough
    // for a thermal pause; the lid opening or a power-source change since the pause is. A battery
    // pause still resumes on AC alone.
    #[test]
    fn sec4_2_thermal_resume_needs_the_mac_in_use() {
        let h = hold(15, true, true, paused(Limit::Thermal, 100));
        let bag = |ac_changed_at| Env {
            power: AC_80,
            thermal: Nominal,
            lid_open: false,
            ac_changed_at,
        };
        let at = mono(200);
        assert_eq!(
            limit_action(&h, bag(None), at, MIN_PAUSE),
            LimitAction::Keep
        );
        assert_eq!(
            limit_action(&h, bag(Some(mono(50))), at, MIN_PAUSE),
            LimitAction::Keep,
            "a change before the pause"
        );
        assert_eq!(
            limit_action(&h, bag(Some(mono(150))), at, MIN_PAUSE),
            LimitAction::Resume
        );
        let open = Env {
            lid_open: true,
            ..bag(None)
        };
        assert_eq!(limit_action(&h, open, at, MIN_PAUSE), LimitAction::Resume);
        let battery = hold(15, true, true, paused(Limit::Battery, 100));
        assert_eq!(
            limit_action(&battery, bag(None), at, MIN_PAUSE),
            LimitAction::Resume
        );
    }

    // A DarkWake with nominal thermal never resumes a thermal pause: with the lid closed (in a bag,
    // or on an external display) and no power-source change since the pause, no amount of time
    // and no cool reading is enough.
    #[test]
    fn dark_wake_with_nominal_thermal_never_resumes() {
        let h = hold(15, true, true, paused(Limit::Thermal, 100));
        for power in [AC_80, BATTERY_80, Power::Absent, Power::Unknown] {
            for thermal in [Nominal, ThermalLevel::Moderate, Trapping] {
                for now in [160, 3_600, 86_400 * 30] {
                    let dark = Env {
                        power,
                        thermal,
                        lid_open: false,
                        ac_changed_at: Some(mono(99)),
                    };
                    assert_eq!(
                        limit_action(&h, dark, mono(now), MIN_PAUSE),
                        LimitAction::Keep,
                        "{power:?} {thermal:?} at {now}"
                    );
                }
            }
        }
    }
}
