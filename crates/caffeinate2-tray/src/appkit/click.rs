//! Click routing for left, right, Control and Option clicks and keyboard activation, all in this
//! one module because it is checked by hand on every macOS release: each kind of click, and
//! keyboard activation, in each icon state.
//!
//! The status button sends its action on left and right mouse-up; the action reads
//! `NSApp.currentEvent` to tell them apart. The menu is attached to the status item only for the
//! one `performClick:` that opens it, which avoids clicks swallowed on macOS 27.

use objc2::MainThreadMarker;
use objc2_app_kit::{NSApplication, NSEventModifierFlags, NSEventType};
use objc2_foundation::{NSInteger, NSProcessInfo, NSTimeInterval};

/// An event older than this is not what triggered the action: VoiceOver's press and keyboard
/// activation reach the button without an event of their own, and `currentEvent` can still be
/// the last one AppKit handled, seconds ago.
const STALE: NSTimeInterval = 0.5;

/// What a status-button action means.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Click {
    /// Start or stop your session, and with Click Also Stops Programs the programs App
    /// Watcher keeps in Lid-Closed Mode too (`LeftClick`).
    Toggle,
    Menu,
    /// The Custom… popover is open: a left click closes it and does nothing else.
    ClosePopover,
}

/// Routes the event that triggered the action: a right mouse-up, or a mouse click with Control
/// or Option held, opens the menu; anything else (a left click, keyboard activation, VoiceOver's
/// press) toggles your session, or closes an open popover. With Left-Click Opens Menu
/// (`left_opens_menu`) those open the menu too, unless they close the popover. Modifiers count
/// only on a mouse event: VoiceOver's VO-Space holds Control and Option, and is a press, not a
/// menu click.
#[must_use]
pub fn route(
    event: Option<(NSEventType, NSEventModifierFlags)>,
    popover_shown: bool,
    left_opens_menu: bool,
) -> Click {
    let menu = event.is_some_and(|(kind, flags)| {
        let right = kind == NSEventType::RightMouseUp || kind == NSEventType::RightMouseDown;
        let left = kind == NSEventType::LeftMouseUp || kind == NSEventType::LeftMouseDown;
        right
            || (left
                && (flags.contains(NSEventModifierFlags::Control)
                    || flags.contains(NSEventModifierFlags::Option)))
    });
    if menu {
        Click::Menu
    } else if popover_shown {
        Click::ClosePopover
    } else if left_opens_menu {
        Click::Menu
    } else {
        Click::Toggle
    }
}

/// Whether the popover counts as open for this click: it is shown, or the mouse-down of this same
/// click closed it. A transient popover closes on the outside mouse-down, before the button's
/// mouse-up action runs; `closed_by` is the click number of the mouse-down that closed it and
/// `click` this mouse-up's (a mouse-down and its mouse-up share one).
#[must_use]
pub fn popover_was_open(
    shown: bool,
    closed_by: Option<NSInteger>,
    click: Option<NSInteger>,
) -> bool {
    shown || closed_by.is_some_and(|n| click == Some(n))
}

/// The click number of the current event when it is of type `kind`, a left mouse event.
#[must_use]
pub fn click_number(mtm: MainThreadMarker, kind: NSEventType) -> Option<NSInteger> {
    let event = NSApplication::sharedApplication(mtm).currentEvent()?;
    // `eventNumber` raises for anything but a mouse event, so the type is checked first.
    let left = kind == NSEventType::LeftMouseDown || kind == NSEventType::LeftMouseUp;
    (left && event.r#type() == kind).then(|| event.eventNumber())
}

/// The event being handled now, unless it is stale (see [`fresh`]).
#[must_use]
pub fn current(mtm: MainThreadMarker) -> Option<(NSEventType, NSEventModifierFlags)> {
    let event = NSApplication::sharedApplication(mtm).currentEvent()?;
    let uptime = NSProcessInfo::processInfo().systemUptime();
    fresh(event.timestamp(), uptime).then(|| (event.r#type(), event.modifierFlags()))
}

/// Whether an event stamped `timestamp` (seconds of system uptime) is recent at `uptime`.
#[must_use]
pub fn fresh(timestamp: NSTimeInterval, uptime: NSTimeInterval) -> bool {
    uptime - timestamp <= STALE
}

#[cfg(test)]
mod tests {
    use objc2_app_kit::{NSEventModifierFlags as F, NSEventType as T};

    use super::{Click, fresh, popover_was_open, route};

    // The click table, and keyboard activation, which has no mouse event.
    #[test]
    fn t6_4_click_routing() {
        let none = F::empty();
        assert_eq!(
            route(Some((T::LeftMouseUp, none)), false, false),
            Click::Toggle
        );
        assert_eq!(
            route(Some((T::RightMouseUp, none)), false, false),
            Click::Menu
        );
        assert_eq!(
            route(Some((T::LeftMouseUp, F::Control)), false, false),
            Click::Menu
        );
        assert_eq!(
            route(Some((T::LeftMouseUp, F::Option)), false, false),
            Click::Menu
        );
        assert_eq!(route(Some((T::KeyDown, none)), false, false), Click::Toggle);
        assert_eq!(route(None, false, false), Click::Toggle);
        assert_eq!(
            route(Some((T::LeftMouseUp, none)), true, false),
            Click::ClosePopover
        );
        assert_eq!(
            route(Some((T::RightMouseUp, none)), true, false),
            Click::Menu
        );
    }

    // With Left-Click Opens Menu every click and press opens the menu, except one that closes
    // the popover.
    #[test]
    fn t6_4_left_click_opens_the_menu_when_asked() {
        let none = F::empty();
        assert_eq!(
            route(Some((T::LeftMouseUp, none)), false, true),
            Click::Menu
        );
        assert_eq!(route(Some((T::KeyDown, none)), false, true), Click::Menu);
        assert_eq!(route(None, false, true), Click::Menu);
        assert_eq!(
            route(Some((T::LeftMouseUp, none)), true, true),
            Click::ClosePopover
        );
        assert_eq!(
            route(Some((T::RightMouseUp, none)), true, true),
            Click::Menu
        );
    }

    // VoiceOver's VO-Space is a press: its Control-Option key event is not a menu click, nor is
    // any other keyboard event with modifiers.
    #[test]
    fn t6_4_vo_space_toggles() {
        let vo = F::Control | F::Option;
        assert_eq!(route(Some((T::KeyDown, vo)), false, false), Click::Toggle);
        assert_eq!(route(Some((T::KeyUp, vo)), false, false), Click::Toggle);
        assert_eq!(
            route(Some((T::FlagsChanged, vo)), false, false),
            Click::Toggle
        );
        assert_eq!(
            route(Some((T::KeyDown, vo)), true, false),
            Click::ClosePopover
        );
        assert_eq!(route(Some((T::LeftMouseUp, vo)), false, false), Click::Menu);
    }

    // A `currentEvent` left over from an earlier click does not route a later press.
    #[test]
    fn t6_4_a_stale_event_is_ignored() {
        assert!(fresh(100.0, 100.2));
        assert!(fresh(100.0, 100.5));
        assert!(!fresh(100.0, 101.0));
    }

    // A left click while the popover is open only closes it, also when the transient popover
    // already closed on that click's mouse-down.
    #[test]
    fn t6_4_a_click_that_closed_the_popover_does_not_toggle() {
        assert!(popover_was_open(true, None, Some(7)));
        assert!(popover_was_open(false, Some(7), Some(7)));
        // Closed by an earlier click elsewhere, or by Esc or Return (no mouse-down).
        assert!(!popover_was_open(false, Some(6), Some(7)));
        assert!(!popover_was_open(false, None, Some(7)));
        // Keyboard activation has no click number.
        assert!(!popover_was_open(false, Some(7), None));
    }
}
