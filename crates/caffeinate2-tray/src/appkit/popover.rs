//! The Custom… popover: one text field and a button, with Return, Esc and click-outside
//! behaviour.
//!
//! A transient `NSPopover` anchored to the status button, laid out with stack views and Auto
//! Layout: a label, the field beside its button, and a live preview line. The field's delegate and
//! the button's target is the tray's [`Delegate`], which calls [`evaluate`] on every edit and on
//! Return or the button. Showing it activates the tray, so the field takes the keyboard; when it
//! closes, the app that was in front before gets the focus back. A field that cannot be used is
//! read out to VoiceOver when Return or the button is pressed.

use std::cell::RefCell;

use objc2::MainThreadMarker;
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_app_kit::{
    NSAccessibility as _, NSApplication, NSApplicationActivationOptions, NSBezelStyle, NSButton,
    NSColor, NSLayoutAttribute, NSLayoutConstraintOrientation, NSLineBreakMode, NSPopover,
    NSPopoverBehavior, NSRunningApplication, NSStackView, NSStatusBarButton, NSTextField,
    NSUserInterfaceLayoutOrientation, NSView, NSViewController, NSWorkspace,
};
use objc2_foundation::{NSArray, NSEdgeInsets, NSRectEdge, NSString};

use super::app::{self, Delegate};
use super::ffi;
use crate::core::{Cmd, Preview, custom_command, custom_preview, parse_custom};
use jiff::tz::TimeZone;

/// The field's narrowest width, in points; the popover is as wide as its content needs.
const FIELD_WIDTH: f64 = 200.0;
const MARGIN: f64 = 12.0;
const SPACING: f64 = 8.0;

/// The preview line and the command Return would send for the field's `text`, at `now_unix`,
/// with clock times resolved and shown in `zone` on the clock the locale uses (`clock12`). An
/// empty field shows no preview and sends nothing.
#[must_use]
pub fn evaluate(
    text: &str,
    now_unix: i64,
    session_on: bool,
    zone: &TimeZone,
    clock12: bool,
) -> (Option<Preview>, Option<Cmd>) {
    if text.trim().is_empty() {
        return (None, None);
    }
    let parsed = parse_custom(text);
    let target = parsed.target(now_unix, zone);
    let preview = custom_preview(parsed, target, now_unix, zone, clock12);
    let cmd = custom_command(parsed, text, target, session_on);
    (Some(preview), cmd)
}

/// What the popover asks for when it shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Prompt {
    /// Also what VoiceOver reads for the field.
    pub label: &'static str,
    pub placeholder: &'static str,
    pub button: &'static str,
}

/// The popover and its live views.
#[derive(Debug)]
pub struct Custom {
    popover: Retained<NSPopover>,
    content: Retained<NSView>,
    label: Retained<NSTextField>,
    field: Retained<NSTextField>,
    button: Retained<NSButton>,
    preview: Retained<NSTextField>,
    /// The app in front when the popover opened, to give the focus back to.
    previous: RefCell<Option<Retained<NSRunningApplication>>>,
}

impl Custom {
    /// The popover, its field and button wired to `delegate` (none in the renderer test).
    #[must_use]
    pub fn new(mtm: MainThreadMarker, delegate: Option<&Delegate>) -> Custom {
        let label = NSTextField::labelWithString(&NSString::new(), mtm);
        let field = NSTextField::textFieldWithString(&NSString::new(), mtm);
        if let Some(delegate) = delegate {
            app::set_field_delegate(&field, delegate);
        }
        field
            .widthAnchor()
            .constraintGreaterThanOrEqualToConstant(FIELD_WIDTH)
            .setActive(true);
        let button = NSButton::new(mtm);
        button.setBezelStyle(NSBezelStyle::Push);
        // The default button: drawn in the accent colour; Return reaches the field's delegate
        // first, which does the same.
        button.setKeyEquivalent(&NSString::from_str("\r"));
        if let Some(delegate) = delegate {
            app::wire_button(&button, delegate, app::ButtonAction::CustomConfirm);
        }
        let row = NSStackView::stackViewWithViews(
            &NSArray::from_retained_slice(&[
                Retained::into_super(Retained::into_super(field.clone())),
                Retained::into_super(Retained::into_super(button.clone())),
            ]),
            mtm,
        );
        row.setOrientation(NSUserInterfaceLayoutOrientation::Horizontal);
        row.setSpacing(SPACING);
        let preview = NSTextField::labelWithString(&NSString::new(), mtm);
        // A long line is cut short rather than widening the popover.
        preview.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
        preview.setContentCompressionResistancePriority_forOrientation(
            1.0,
            NSLayoutConstraintOrientation::Horizontal,
        );
        let stack = NSStackView::stackViewWithViews(
            &NSArray::from_retained_slice(&[
                Retained::into_super(Retained::into_super(label.clone())),
                Retained::into_super(row),
                Retained::into_super(Retained::into_super(preview.clone())),
            ]),
            mtm,
        );
        stack.setOrientation(NSUserInterfaceLayoutOrientation::Vertical);
        stack.setAlignment(NSLayoutAttribute::Leading);
        stack.setSpacing(SPACING);
        stack.setEdgeInsets(NSEdgeInsets {
            top: MARGIN,
            left: MARGIN,
            bottom: MARGIN,
            right: MARGIN,
        });
        let content: Retained<NSView> = Retained::into_super(stack);
        let controller = NSViewController::new(mtm);
        controller.setView(&content);
        let popover = NSPopover::new(mtm);
        popover.setContentViewController(Some(&controller));
        // Esc and a click outside close it.
        popover.setBehavior(NSPopoverBehavior::Transient);
        if let Some(delegate) = delegate {
            popover.setDelegate(Some(ProtocolObject::from_ref(delegate)));
        }
        Custom {
            popover,
            content,
            label,
            field,
            button,
            preview,
            previous: RefCell::new(None),
        }
    }

    /// Empties the field, sets the prompt and shows the popover under `anchor`, with the
    /// keyboard in the field.
    pub fn show(&self, mtm: MainThreadMarker, anchor: &NSStatusBarButton, prompt: Prompt) {
        self.prepare(prompt);
        let me = NSRunningApplication::currentApplication();
        let front = NSWorkspace::sharedWorkspace().frontmostApplication();
        *self.previous.borrow_mut() = front.filter(|a| **a != *me);
        // The field takes focus only in an active app.
        NSApplication::sharedApplication(mtm).activate();
        self.popover.showRelativeToRect_ofView_preferredEdge(
            anchor.bounds(),
            anchor,
            NSRectEdge::MinY,
        );
        if let Some(window) = self.field.window() {
            window.makeFirstResponder(Some(&self.field));
        }
    }

    /// Sets the prompt on an empty field and sizes the popover to fit, without showing it.
    pub fn prepare(&self, prompt: Prompt) {
        let label = NSString::from_str(prompt.label);
        self.label.setStringValue(&label);
        self.field.setAccessibilityLabel(Some(&label));
        self.field
            .setPlaceholderString(Some(&NSString::from_str(prompt.placeholder)));
        self.button.setTitle(&NSString::from_str(prompt.button));
        self.field.setStringValue(&NSString::new());
        self.set_preview(None, false);
        self.content.layoutSubtreeIfNeeded();
        self.popover.setContentSize(self.content.fittingSize());
    }

    #[must_use]
    pub fn is_shown(&self) -> bool {
        self.popover.isShown()
    }

    pub fn close(&self) {
        self.popover.close();
    }

    /// The popover closed: the app that was in front before gets the focus back, unless the
    /// user has moved to another app meanwhile (then this app is no longer active).
    pub fn closed(&self, mtm: MainThreadMarker) {
        let previous = self.previous.borrow_mut().take();
        if let Some(app) = previous
            && NSApplication::sharedApplication(mtm).isActive()
            && !app.isTerminated()
        {
            app.activateWithOptions(NSApplicationActivationOptions::empty());
        }
    }

    #[must_use]
    pub fn text(&self) -> String {
        self.field.stringValue().to_string()
    }

    /// Shows `preview`, in the system red for an error line (`None` clears it), and enables the
    /// button when the field `ready` to send.
    pub fn set_preview(&self, preview: Option<&Preview>, ready: bool) {
        let text = preview.map_or("", |p| p.text.as_str());
        self.preview.setStringValue(&NSString::from_str(text));
        let colour = if preview.is_some_and(|p| p.error) {
            NSColor::systemRedColor()
        } else {
            NSColor::secondaryLabelColor()
        };
        self.preview.setTextColor(Some(&colour));
        self.button.setEnabled(ready);
    }

    /// Reads `text` out to VoiceOver: why the field cannot be used.
    pub fn announce(&self, text: &str) {
        ffi::announce(self.field.as_ref(), text);
    }

    /// The views, for the renderer test.
    #[must_use]
    pub fn parts(&self) -> (&NSView, &NSTextField, &NSButton, &NSTextField) {
        (&self.content, &self.field, &self.button, &self.preview)
    }
}

#[cfg(test)]
mod tests {
    use jiff::civil::date;
    use jiff::tz::{Offset, TimeZone};

    use crate::core::Cmd;

    use super::evaluate;

    fn fixed(hours: i8) -> TimeZone {
        TimeZone::fixed(Offset::constant(hours))
    }

    /// Unix seconds of a wall-clock time in `zone`.
    fn wall(zone: &TimeZone, d: (i16, i8, i8), h: i8, m: i8) -> i64 {
        let dt = date(d.0, d.1, d.2).at(h, m, 0, 0);
        zone.to_zoned_datetime(dt)
            .expect("valid")
            .timestamp()
            .as_second()
    }

    // The field's preview and the command Return sends, through the shell's zone.
    #[test]
    fn t1b_the_popover_resolves_clock_times_and_sends_durations_as_text() {
        let zone = fixed(0);
        let now = wall(&zone, (2026, 11, 21), 14, 0);
        let (p, cmd) = evaluate("17:30", now, false, &zone, false);
        let p = p.expect("a preview");
        assert!(!p.error);
        assert_eq!(p.text, "Until 17:30");
        let at = wall(&zone, (2026, 11, 21), 17, 30);
        assert!(matches!(cmd, Some(Cmd::StartUntil(t)) if t.unix_secs() == at));
        let (_, cmd) = evaluate("until 9:00", now, true, &zone, false);
        assert!(matches!(cmd, Some(Cmd::ChangeUntil(_))));
        let (p, cmd) = evaluate("1h30m", now, true, &zone, false);
        assert!(p.is_some_and(|p| !p.error));
        assert_eq!(cmd, Some(Cmd::CustomEntered("1h30m".to_owned())));
        let (p, cmd) = evaluate("45", now, false, &zone, false);
        assert!(p.is_some_and(|p| p.error && p.text == "Add a unit, like 45m"));
        assert_eq!(cmd, None);
        let (p, cmd) = evaluate("5:30pm", now, false, &zone, false);
        let at = wall(&zone, (2026, 11, 21), 17, 30);
        assert!(p.is_some_and(|p| p.text == "Until 17:30"));
        assert!(matches!(cmd, Some(Cmd::StartUntil(t)) if t.unix_secs() == at));
        let (p, cmd) = evaluate("1h 1h", now, false, &zone, false);
        assert!(p.is_some_and(|p| p.error && p.text == "Give hours only once"));
        assert_eq!(cmd, None);
        let (p, cmd) = evaluate("1h banana", now, false, &zone, false);
        assert!(p.is_some_and(|p| p.error && p.text == "Try 45m, 1h 30m or 17:30"));
        assert_eq!(cmd, None);
        assert_eq!(evaluate("  ", now, false, &zone, false), (None, None));
    }

    // At −06:00: the field's clock times are local, and the preview shows local times, for a clock
    // time and for a duration alike; a time already past today is tomorrow's.
    #[test]
    fn t1b_the_popover_previews_local_times_west_of_utc() {
        let zone = fixed(-6);
        let now = wall(&zone, (2026, 11, 21), 14, 0);
        let (p, cmd) = evaluate("17:30", now, false, &zone, false);
        let p = p.expect("a preview");
        assert_eq!(p.text, "Until 17:30");
        let at = wall(&zone, (2026, 11, 21), 17, 30);
        assert!(matches!(cmd, Some(Cmd::StartUntil(t)) if t.unix_secs() == at));
        let (p, _) = evaluate("1h30m", now, false, &zone, false);
        assert_eq!(p.expect("a preview").text, "Until 15:30");
        let (p, _) = evaluate("until 9am", now, false, &zone, false);
        let p = p.expect("a preview");
        assert_eq!(p.text, "Until 09:00 tomorrow");
    }

    // Bug 4.9: the preview's time uses the offset at the target, not at now.
    #[test]
    fn t1b_the_preview_crosses_a_daylight_saving_change() {
        let zone = TimeZone::get("America/New_York").expect("tzdb");
        // 2026-11-01 00:30 EDT; three hours later the clock reads 02:30 EST.
        let now = wall(&zone, (2026, 11, 1), 0, 30);
        let (p, _) = evaluate("3h", now, false, &zone, false);
        let p = p.expect("a preview");
        assert_eq!(p.text, "Until 02:30");
    }
}
