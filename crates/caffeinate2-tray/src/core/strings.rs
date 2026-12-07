//! Every user-facing string of the menu bar app, with named placeholders (`{name}`, `{duration}`,
//! `{time}`, `{floor}`): menu titles and subtitles, tooltips, the accessibility label and the
//! Custom… popover's messages. No translations in 1.0.

use caffeinate2_ipc::client::{ClientError, InstallError};

/// Replaces each `{name}` in `template` with its value.
pub(super) fn fill(template: &str, args: &[(&str, &str)]) -> String {
    let mut out = template.to_owned();
    for (name, value) in args {
        out = out.replace(&format!("{{{name}}}"), value);
    }
    out
}

// Status header, first match wins.
pub(super) const HEADER_PAUSED: &str = "Lid-Closed Mode paused";
pub(super) const HEADER_SESSION_LID: &str = "Keeping your Mac awake, even with the lid closed";
pub(super) const HEADER_PROGRAMS_LID: &str = "Programs can run with the lid closed";
pub(super) const HEADER_CAFF: &str = "caff is keeping your Mac awake, even with the lid closed";
pub(super) const HEADER_OUTSIDE: &str = "Sleep is turned off outside caffeinate2";
pub(super) const HEADER_STRANDED: &str = "Sleep was left turned off by caffeinate2's helper";
pub(super) const HEADER_BATTERY: &str = "On battery: your Mac sleeps normally";
pub(super) const HEADER_SESSION: &str = "Keeping your Mac awake";
pub(super) const HEADER_OFF: &str = "Mac sleeps normally";

// Tooltip and accessibility label.
pub(super) const TOOLTIP: &str = "caffeinate2: {header}";
pub(super) const TOOLTIP_BADGED: &str = "caffeinate2: {header}. Needs attention";
// What a left click does, after the tooltip.
pub(super) const CLICK_START: &str = "Click to keep awake";
pub(super) const CLICK_STOP: &str = "Click to stop";
pub(super) const CLICK_STOP_ALL: &str = "Click to stop, and to ignore programs this time";
pub(super) const CLICK_STOP_PROGRAMS: &str = "Click to ignore programs this time";

// Settings problems.
pub(super) const SETTINGS_SYNTAX: &str = "Settings File Has an Error";
pub(super) const SETTINGS_SYNTAX_LINE: &str = "Line {line}: {msg}. Using your last good settings.";
pub(super) const SETTINGS_SYNTAX_NO_LINE: &str = "{msg}. Using your last good settings.";
pub(super) const SETTINGS_VALUE: &str = "Settings File Has a Bad Value";
pub(super) const SETTINGS_VALUES: &str = "Settings File Has Bad Values";
pub(super) const SETTINGS_VALUE_ITEM: &str = "{key}: {error}";
pub(super) const SETTINGS_VALUE_ONE: &str = "{items}. Using the default.";
pub(super) const SETTINGS_VALUE_MANY: &str = "{items}. Using the defaults.";
pub(super) const SETTINGS_UNKNOWN: &str = "Settings File Has Unknown Settings";
pub(super) const SETTINGS_UNKNOWN_SUB: &str = "Ignoring: {keys}";

// Sleep turned off outside caffeinate2.
pub(super) const OUTSIDE: &str = "Your Mac Won't Sleep, Even With the Lid Closed";
pub(super) const OUTSIDE_SUB: &str =
    "Set by pmset or another app. Click to copy the command that undoes it";
/// What [`OUTSIDE`]'s row copies: the helper has no request that turns sleep back on for a
/// setting it does not own, so the user runs it.
pub(super) const UNDO_SLEEP_OFF: &str = "sudo pmset -a disablesleep 0";
pub(super) const STRANDED: &str = "Check the Helper Again";
pub(super) const STRANDED_SUB: &str =
    "No caffeinate2 hold needs sleep off. To undo: sudo pmset -a disablesleep 0";

// The helper row.
pub(super) const INSTALL_HELPER: &str = "Install Helper…";
pub(super) const INSTALL_HELPER_SUB: &str = "Needed for Lid-Closed Mode. Asks for your password.";
pub(super) const UPDATE_HELPER: &str = "Update Helper…";
pub(super) const INCOMPATIBLE_SUB: &str =
    "The installed helper is too old for this app. Asks for your password.";
pub(super) const STALE_SUB: &str =
    "The installed helper is from another build. Asks for your password.";
pub(super) const NOT_RUNNING: &str = "Helper Isn't Running";
pub(super) const NOT_RUNNING_SUB: &str = "Turn it on in Login Items & Extensions";
pub(super) const CHECK_AGAIN: &str = "Check Again";
pub(super) const UNINSTALL_HELPER: &str = "Uninstall Helper…";
pub(super) const UNINSTALL_HELPER_SUB: &str =
    "Removes Lid-Closed Mode's helper. Asks for your password.";
pub(super) const UNINSTALLING: &str = "Uninstalling Helper…";
pub(super) const NOT_ADMIN: &str = "Lid-Closed Mode Needs an Administrator Account";
pub(super) const INSTALLING: &str = "Installing Helper…";

// The limit row.
pub(super) const RESUME: &str = "Resume Lid-Closed Mode";
pub(super) const STOPPED_BATTERY_SUB: &str = "Lid-Closed Mode stops at {floor}% on battery";
/// The same latch once the floor is off: no percentage is ever shown for an off floor.
pub(super) const STOPPED_BATTERY_OFF_SUB: &str = "Lid-Closed Mode stopped at low battery";
pub(super) const STOPPED_THERMAL_SUB: &str =
    "Lid-Closed Mode stopped so your Mac could sleep to cool down";
pub(super) const STOPPED_OVERRIDE_SUB: &str = "Sleep was turned back on outside caffeinate2";
pub(super) const STOPPED_ERROR_SUB: &str = "The helper failed: {error}";
pub(super) const STOPPED_UNSUPPORTED_SUB: &str =
    "This version of macOS doesn't let the helper turn sleep off";
pub(super) const PAUSED_BATTERY: &str = "Paused: Low Battery";
pub(super) const PAUSED_BATTERY_SUB: &str = "Resumes when plugged in or back at {resume}%";
pub(super) const PAUSED_BATTERY_SUB_AC: &str = "Resumes when plugged in";
pub(super) const PAUSED_THERMAL: &str = "Paused: Mac Is Too Hot";
pub(super) const PAUSED_THERMAL_SUB: &str = "Resumes once cool with the lid open";

// Error rows.
pub(super) const ERROR_SCREEN_ON: &str = "Couldn't Keep the Screen On";
pub(super) const ERROR_AWAKE: &str = "Couldn't Keep the Mac Awake";
pub(super) const ERROR_UNLOCKED: &str = "Couldn't Keep the Screen Unlocked";
pub(super) const ERROR_DISKS: &str = "Couldn't Keep Disks Spinning";
pub(super) const ERROR_INSTALL: &str = "Couldn't Install the Helper";
pub(super) const ERROR_UNINSTALL: &str = "Couldn't Uninstall the Helper";
pub(super) const ERROR_LOGIN_ITEM: &str = "Couldn't Change Start at Login";
pub(super) const ERROR_CONFIG_WRITE: &str = "Couldn't Save Settings";
pub(super) const ERROR_LOCAL_SUB: &str = "{error} · Click to dismiss";
pub(super) const ERROR_CONFIG_WRITE_SUB: &str = "{error}. The change lasts until you quit.";

// Session rows.
pub(super) const KEEP_AWAKE: &str = "Keep Awake";
pub(super) const UNTIL_YOU_STOP: &str = "Until you stop it";
pub(super) const KEEP_AWAKE_FOR: &str = "Keep Awake For";
pub(super) const STOP: &str = "Stop Keeping Awake";
pub(super) const ON_SINCE: &str = "On since {time}";
pub(super) const LEFT_UNTIL: &str = "{duration} left, until {time}";
pub(super) const CHANGE_TIME: &str = "Change Time";
pub(super) const UNTIL_STOPPED: &str = "Until Stopped";
pub(super) const PRESET_15M: &str = "15 Minutes";
pub(super) const PRESET_30M: &str = "30 Minutes";
pub(super) const PRESET_1H: &str = "1 Hour";
pub(super) const PRESET_2H: &str = "2 Hours";
pub(super) const PRESET_4H: &str = "4 Hours";
pub(super) const PRESET_8H: &str = "8 Hours";
pub(super) const CUSTOM: &str = "Custom…";

// Options.
pub(super) const SCREEN_ON: &str = "Keep Screen On";
pub(super) const LID_CLOSED: &str = "Lid-Closed Mode";
pub(super) const NEEDS_HELPER: &str = "Needs the helper";
pub(super) const MORE_OPTIONS: &str = "More Options";
pub(super) const SCREEN_UNLOCKED: &str = "Keep Screen Unlocked";
pub(super) const SCREEN_UNLOCKED_SUB: &str = "Acts as if you're using the Mac";
pub(super) const PLUGGED_IN_ONLY: &str = "Only When Plugged In";
pub(super) const PLUGGED_IN_ONLY_SUB: &str = "On battery, your Mac sleeps normally";
pub(super) const DISKS: &str = "Keep Disks Spinning";
pub(super) const DISKS_SUB: &str = "Rarely needed with SSDs";
pub(super) const CLICK_STOPS_PROGRAMS: &str = "Click Also Stops Programs";
pub(super) const CLICK_STOPS_PROGRAMS_SUB: &str = "Clicking the icon ignores programs this time";
pub(super) const CLICK_OPENS_MENU_SUB: &str = "A left click opens the menu";
pub(super) const LEFT_CLICK_MENU: &str = "Left-Click Opens Menu";
pub(super) const OPEN_SETTINGS: &str = "Open Settings File";
pub(super) const LID_SAFETY: &str = "Lid-Closed Safety";
pub(super) const BATTERY_FLOOR: &str = "Battery Floor";
pub(super) const FLOOR_OFF: &str = "Off";
pub(super) const FLOOR_PERCENT: &str = "{percent}%";
pub(super) const FLOOR_CUSTOM: &str = "Custom…";
pub(super) const SLEEP_WHEN_HOT: &str = "Sleep When Hot";
pub(super) const SLEEP_WHEN_HOT_SUB: &str = "Stops at macOS's top heat level so the Mac can sleep";
pub(super) const AUTO_RESUME: &str = "Auto-Resume";
pub(super) const AUTO_RESUME_SUB: &str = "After a battery or heat stop, resumes once allowed";
pub(super) const FIX_SETTINGS: &str = "Fix the settings file to change this";

// Live info, only while it matters.
pub(super) const INFO_BATTERY: &str = "Battery {percent}% · stops at {floor}%";
pub(super) const INFO_BATTERY_NO_FLOOR: &str = "Battery {percent}% · no battery floor";
pub(super) const INFO_HOT: &str = "Your Mac Is Running Hot";
pub(super) const INFO_HOT_SUB: &str = "Lid-Closed Mode stops if it gets hotter";
pub(super) const INFO_SCREEN_PAUSED: &str = "Screen hold paused while lid is closed";

// Notifications.
pub(super) const NOTE_PAUSED: &str = "Lid-Closed Mode Paused";
pub(super) const NOTE_PAUSED_BATTERY: &str =
    "The battery is at {floor}%. It resumes when your Mac is plugged in or back at {resume}%.";
pub(super) const NOTE_PAUSED_BATTERY_AC: &str =
    "The battery is at {floor}%. It resumes when your Mac is plugged in.";
pub(super) const NOTE_PAUSED_THERMAL: &str = "Your Mac is too hot. It resumes when it cools down.";
pub(super) const NOTE_STOPPED: &str = "Lid-Closed Mode Stopped";
pub(super) const NOTE_STOPPED_BATTERY: &str =
    "The battery reached {floor}%, so your Mac can sleep. Resume it from the menu.";
pub(super) const NOTE_STOPPED_THERMAL: &str =
    "Your Mac got too hot, so it can sleep. Resume it from the menu.";
pub(super) const NOTE_ENDED: &str = "Keep Awake Ended";
pub(super) const NOTE_ENDED_BODY: &str = "The time you set is up. Your Mac can sleep again.";

// `caff`'s keep-awakes outside the tray.
pub(super) const OTHERS: &str = "Also Keeping Awake";
pub(super) const OTHER_LEFT: &str = "PID {pid} · {duration} left";
pub(super) const OTHER_UNTIL_STOPPED: &str = "PID {pid} · until stopped";
pub(super) const OTHER_ENDING: &str = "PID {pid} · ending";
pub(super) const OTHER_LID: &str = "{text} · Lid-Closed Mode";
pub(super) const STOP_SESSION: &str = "Stop Session";

// Programs.
pub(super) const MORE_PROGRAMS: &str = "{count} More";
pub(super) const PREVENTING_SUB: &str = "Keeping your Mac awake";
pub(super) const PROGRAMS: &str = "App Watcher";
pub(super) const WATCH: &str = "Watch Active Apps";
pub(super) const WATCH_SUB: &str = "Apps keeping your Mac awake get Lid-Closed Mode";
pub(super) const IGNORED_THIS_TIME: &str = "Ignored this time";
pub(super) const IGNORED_UNTIL: &str = "Ignored until {time}";
pub(super) const IGNORED_ALWAYS: &str = "Always ignored";
pub(super) const RELEASING: &str = "Finished · Lid-Closed Mode ends in a few seconds";
pub(super) const STOPPED_BATTERY: &str = "Stopped · low battery";
pub(super) const STOPPED_THERMAL: &str = "Stopped · too hot";
pub(super) const STOPPED_OVERRIDE: &str = "Stopped · sleep was turned back on";
pub(super) const STOPPED_ERROR: &str = "Stopped · helper error";
pub(super) const STOPPED_UNSUPPORTED: &str = "Stopped · not supported on this macOS";
pub(super) const PAUSED_BATTERY_ROW: &str = "Paused · low battery";
pub(super) const PAUSED_THERMAL_ROW: &str = "Paused · too hot";
pub(super) const RECONNECTING: &str = "Reconnecting to the helper…";
pub(super) const CONNECTING: &str = "Starting Lid-Closed Mode…";
pub(super) const RUNNING: &str = "In Lid-Closed Mode · {duration}";
pub(super) const NEEDS_HELPER_ROW: &str = "Needs the helper for Lid-Closed Mode";
pub(super) const WAITING_FOR_HELPER: &str = "Waiting for the helper";
pub(super) const NEEDS_ADMIN_ROW: &str = "Needs an administrator account";
pub(super) const WAITING: &str = "Waiting for Lid-Closed Mode";
pub(super) const IGNORE_HEADER: &str = "Ignore";
pub(super) const THIS_TIME: &str = "This Time";
pub(super) const FOR_1H: &str = "For 1 Hour";
pub(super) const FOR_8H: &str = "For 8 Hours";
pub(super) const ALWAYS: &str = "Always";
pub(super) const RUN_AGAIN: &str = "Stop Ignoring";
pub(super) const ALWAYS_IGNORE: &str = "Always Ignore";
pub(super) const IGNORED_PROGRAMS: &str = "Ignored Programs";
pub(super) const IGNORED_PROGRAMS_HEADER: &str = "Click to stop ignoring";

// Footer.
pub(super) const LOGIN_ITEM: &str = "Start at Login";
pub(super) const ABOUT: &str = "About caffeinate2 {version}";
pub(super) const QUIT: &str = "Quit caffeinate2";
pub(super) const QUIT_SUB: &str = "Your Mac can sleep again";

// Durations: elapsed rounds down, remaining rounds up.
pub(super) const MINUTES: &str = "{m} min";
pub(super) const HOURS: &str = "{h} h";
pub(super) const HOURS_MINUTES: &str = "{h} h {m} min";
// The countdown beside the icon.
pub(super) const COUNTDOWN_MINUTES: &str = "{m}m";
pub(super) const COUNTDOWN_HOURS: &str = "{h}h";
pub(super) const COUNTDOWN_HOURS_MINUTES: &str = "{h}h {m}m";

// What the tray puts on its assertions and helper holds.
pub(super) const LOCAL_DETAILS: &str = "Kept awake from the menu bar";
pub(super) const LOCAL_DETAILS_UNTIL: &str = "Kept awake from the menu bar until {time}";
pub(super) const HOLD_SESSION: &str = "menu bar";
pub(super) const HOLD_PROGRAM: &str = "menu bar: {name}";

// The Custom… popover.
/// The popover's label, also what VoiceOver reads.
pub const CUSTOM_LABEL: &str = "Keep awake for";
/// The field's examples, by the clock the locale shows.
pub(super) const CUSTOM_PLACEHOLDER: &str = "45m, 1h 30m, 17:30";
pub(super) const CUSTOM_PLACEHOLDER_12: &str = "45m, 1h 30m, 5:30pm";
pub(super) const CUSTOM_START: &str = "Start";
pub(super) const CUSTOM_CHANGE: &str = "Change";
pub(super) const PREVIEW_UNTIL: &str = "Until {time}";
pub(super) const PREVIEW_ADD_UNIT: &str = "Add a unit, like 45m";
// The core WHEN parser's errors, as `caff` words them.
pub(super) const PREVIEW_TOO_SHORT: &str = "At least 1 second";
pub(super) const PREVIEW_TOO_LONG: &str = "At most 365 days";
pub(super) const PREVIEW_REPEATED: &str = "Give {unit} only once";
pub(super) const PREVIEW_TRY: &str = "Try 45m, 1h 30m or 17:30";
pub(super) const PREVIEW_TRY_12: &str = "Try 45m, 1h 30m or 5:30pm";

// The popover asking for a battery floor.
pub(super) const FLOOR_LABEL: &str = "Stop on battery at";
pub(super) const FLOOR_PLACEHOLDER: &str = "1 to 100%";
pub(super) const FLOOR_SET: &str = "Set";
pub(super) const FLOOR_PREVIEW: &str = "Lid-Closed Mode stops at {percent}% on battery";
pub(super) const FLOOR_TRY: &str = "Enter a percent from 1 to 100";

/// `<IOReturn name> (<hex>)` for a local assertion failure.
pub(super) fn io_return(code: Option<libcaff::IoReturn>) -> String {
    code.map_or_else(|| "IOReturn error".to_owned(), |code| code.to_string())
}

/// The Install error row's subtitle: the client's message.
pub(super) fn install_error(e: &InstallError) -> String {
    match e {
        InstallError::Cancelled => "Cancelled".to_owned(),
        InstallError::Failed { status, message } if message.is_empty() => {
            format!("The installer failed with status {status}")
        }
        InstallError::Failed { message, .. } => message.clone(),
        InstallError::Client(e) => client_error(e),
    }
}

fn client_error(e: &ClientError) -> String {
    match e {
        ClientError::NotInstalled => "The helper isn't installed".to_owned(),
        ClientError::NotRunning => "The helper isn't running".to_owned(),
        ClientError::NotAdmin => "Needs an administrator account".to_owned(),
        ClientError::Incompatible { proto } => {
            format!("The helper speaks another protocol ({proto})")
        }
        ClientError::Timeout => "The helper did not answer".to_owned(),
        ClientError::Refused { name, .. } => format!("The helper refused: {name}"),
        ClientError::Io(msg) => msg.clone(),
    }
}
