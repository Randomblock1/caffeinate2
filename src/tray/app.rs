use crate::entirely::helper_ipc::{HelperClient, HolderProcess};
use crate::sleep::sleep_mode::SleepMode;
use crate::tray::error::TrayError;
use crate::tray::menu::{
    MenuAction, MenuHandles, build_menu, handle_menu_event, install_menu, sync_menu_to_snapshot,
};
use crate::tray::single_instance;
use crate::tray::state::{AppState, PendingEnableOutcome, PendingInstallOutcome};
use crate::tray::upgrade_dialog::{self, UpgradeChoice};
use crate::tray::wait_window::{self, WaitWindow, WaitWindowMsg};
use objc2_foundation::MainThreadMarker;
use signal_hook::{
    consts::{SIGINT, SIGTERM},
    iterator::Signals,
};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;
use tray_icon::{TrayIconBuilder, TrayIconEvent};

/// Longest the main event pump will block when otherwise idle, so an
/// off-main-thread shutdown signal is noticed promptly (see the pump call site).
const SHUTDOWN_POLL_INTERVAL: Duration = Duration::from_secs(1);

/// How often to ask the helper who holds Entirely mode, for the menu's
/// "Also keeping the Mac awake" entries. A hold changes nothing a user notices
/// until the lid closes, so a slow cadence is enough to make it visible.
const HOLDER_POLL_INTERVAL: Duration = Duration::from_secs(15);

/// Poll the helper's holder list off the main thread (each poll is a socket
/// RPC), sending it only when it changes and waking the run loop to apply it.
/// An unreachable helper or failed query reads as no holders. Ends when the
/// receiver is gone; otherwise it dies with the process.
fn spawn_holder_poller() -> mpsc::Receiver<Vec<HolderProcess>> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let client = HelperClient::new();
        let mut last: Option<Vec<HolderProcess>> = None;
        loop {
            let holders = client
                .status()
                .map(|status| status.processes)
                .unwrap_or_default();
            if last.as_ref() != Some(&holders) {
                if tx.send(holders.clone()).is_err() {
                    return;
                }
                crate::tray::macos_activation::wake_event_loop();
                last = Some(holders);
            }
            thread::sleep(HOLDER_POLL_INTERVAL);
        }
    });
    rx
}

/// Set by the signal thread when SIGINT/SIGTERM arrives. A flag rather than a
/// channel because more than the run loop has to see it: a modal dialog runs
/// its own nested event loop, and must tear itself down instead of holding the
/// process (and its sleep assertions) open until somebody clicks a button.
static SHUTDOWN_REQUESTED: AtomicBool = AtomicBool::new(false);

/// Whether the process has been asked to quit. Long-running main-thread work
/// must poll this and bail out, so `run` reaches the teardown that releases the
/// holds.
pub(crate) fn shutdown_requested() -> bool {
    SHUTDOWN_REQUESTED.load(Ordering::Relaxed)
}

fn poll_stop_conditions(state: &mut AppState) -> bool {
    // `|` (not `||`): every poll must run each tick. `check_app_watch` and
    // `poll_upgrade` both maintain per-tick state (app-seen, clear debounce),
    // so short-circuiting would skip the watcher whenever the timer fires.
    let timeout = state.check_timeout();
    let app_watch = state.check_app_watch();
    let upgrade = state.poll_upgrade();
    timeout | app_watch | upgrade
}

fn poll_pending_enable(state: &mut AppState, tray: &tray_icon::TrayIcon, handles: &MenuHandles) {
    match state.poll_pending_enable() {
        PendingEnableOutcome::Idle | PendingEnableOutcome::Pending => {}
        PendingEnableOutcome::Started => {
            state.set_icon(tray);
            // An async mode change can commit a different selection than the
            // menu currently shows; re-sync the checkboxes to it.
            sync_menu_to_snapshot(handles, &state.menu_snapshot());
        }
        PendingEnableOutcome::Failed {
            error,
            started_by_upgrade,
        } => {
            state.set_icon(tray);
            // Background (upgrade-watcher) failures are already logged,
            // rate-limited, in poll_pending_enable and must not raise the
            // user-facing error tooltip, which is reserved for explicit actions.
            if !started_by_upgrade {
                eprintln!("{error}");
                state.show_error_tooltip(tray, &error.to_string());
            }
            // A failed mode change rolled `config.modes` back; the menu
            // checkbox was optimistically moved to the failed selection when the
            // command ran (muda auto-toggles, then dispatch_command re-synced to
            // it), so re-sync it to the rolled-back state here.
            sync_menu_to_snapshot(handles, &state.menu_snapshot());
        }
    }
}

fn poll_pending_install(state: &mut AppState, tray: &tray_icon::TrayIcon, handles: &MenuHandles) {
    match state.poll_pending_install() {
        PendingInstallOutcome::Idle | PendingInstallOutcome::Pending => {}
        PendingInstallOutcome::Installed => {
            // Upgrade any already-present external assertion right away rather
            // than waiting for the next poll interval.
            state.poll_upgrade();
            state.set_icon(tray);
            // The watcher just committed `upgrade_external`; re-sync the checkbox
            // (a menu rebuild from `menu_dirty`, if any, happens later in the
            // loop and also reflects it).
            sync_menu_to_snapshot(handles, &state.menu_snapshot());
        }
        PendingInstallOutcome::Failed(error) => {
            eprintln!("{error}");
            state.set_icon(tray);
            state.show_error_tooltip(tray, &error.to_string());
            // The install did not commit; re-sync so the optimistically-checked
            // box (muda auto-toggle) returns to unchecked.
            sync_menu_to_snapshot(handles, &state.menu_snapshot());
        }
    }
}

/// Handle a tray click that lands while the watcher is upgrading another
/// program: ask what to do (see [`crate::tray::upgrade_dialog`]) and apply it.
/// The menu structure changes that follow (ignore lists, an upgrade that ended)
/// are picked up by the run loop's `take_menu_dirty` rebuild.
fn handle_upgrade_click(
    mtm: MainThreadMarker,
    state: &mut AppState,
    tray: &tray_icon::TrayIcon,
    apps: &[String],
) {
    let releasing = state.upgrade_releasing();
    let modes = state.modes().to_vec();
    match upgrade_dialog::ask(mtm, apps, &modes, state.time_limit_secs(), releasing) {
        UpgradeChoice::KeepUpgrading => return,
        UpgradeChoice::IgnoreAssertion(name) => state.ignore_assertion_once(&name),
        UpgradeChoice::TakeOver => state.take_over_upgrade_session(),
        UpgradeChoice::IgnoreApp(name) => {
            if let Err(e) = state.ignore_app(&name) {
                eprintln!("{e}");
                state.set_icon(tray);
                state.show_error_tooltip(tray, &e.to_string());
                return;
            }
        }
    }
    state.set_icon(tray);
}

///
/// # Errors
///
/// Returns an error if tray setup or icon decoding fails.
pub fn run() -> Result<(), TrayError> {
    single_instance::acquire_or_exit();
    // Validate we're on the main thread before any AppKit-backed setup runs:
    // init_tray_app, the event-handler/observer installers, and the event-loop
    // pump all assume the main thread. Bail early rather than touch AppKit off it.
    let mtm = MainThreadMarker::new().ok_or(TrayError::NotMainThread)?;
    crate::tray::macos_activation::init_tray_app();
    let (tray_events, menu_events) = crate::tray::macos_activation::install_tray_event_handlers();
    let (workspace_dirty, _workspace_guard) =
        crate::tray::macos_activation::install_workspace_observers();

    thread::spawn(move || {
        let mut signals =
            Signals::new([SIGINT, SIGTERM]).expect("failed to create signal iterator");
        if signals.forever().next().is_some() {
            SHUTDOWN_REQUESTED.store(true, Ordering::Relaxed);
            crate::tray::macos_activation::wake_event_loop();
        }
    });

    // Detect a version-skewed installed helper. The helper is a copied
    // snapshot that launchd keeps serving across package upgrades, so a skew
    // silently misses fixes until the older side (helper or this binary) is
    // updated. Off the main thread: it is a socket RPC.
    thread::spawn(|| {
        use crate::entirely::helper_ipc::HelperStatus;
        let client = HelperClient::new();
        if client.is_available()
            && let Ok(status) = client.status()
            && status.is_stale()
        {
            if status.helper_is_newer() {
                // Reinstalling from this binary would downgrade the helper;
                // the fix is updating this binary instead.
                tracing::warn!(
                    "installed caffeinate2 helper is version {}, this binary is only {}; update this caffeinate2 binary",
                    status.version,
                    HelperStatus::BINARY_VERSION,
                );
            } else {
                tracing::warn!(
                    "installed caffeinate2 helper is version {}, this binary is {}; update it with: sudo caffeinate2 --install-helper",
                    status.version,
                    HelperStatus::BINARY_VERSION,
                );
            }
        }
    });

    // tray-icon requires a running main-thread event loop before creating the icon.
    crate::tray::macos_activation::pump_event_loop(Some(Duration::from_millis(16)));

    // Everything below runs on the main thread only (validated above via `mtm`);
    // muda menu items are not Send, so no locking or sharing is involved.
    let mut state = AppState::new();
    // From the startup cache in `state`, so each icon PNG is decoded once; a
    // corrupt asset still fails here, before any AppKit object exists.
    let icon_off = state.initial_icon()?;
    let initial = state.menu_snapshot();

    // The picker window reports its result back over this channel, drained at
    // the top of the loop so the selection is applied outside the button
    // action (which runs re-entrantly inside the shared event pump).
    let (wait_tx, wait_rx) = mpsc::channel::<WaitWindowMsg>();
    let mut wait_window: Option<WaitWindow> = None;

    let (menu, initial_handles) = build_menu(&initial);
    let tray = TrayIconBuilder::new()
        .with_icon(icon_off)
        .with_icon_as_template(true)
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(false)
        .with_tooltip("caffeinate2")
        .build()
        .map_err(|e| TrayError::TraySetup(e.to_string()))?;
    crate::tray::macos_activation::wake_event_loop();

    let mut handles = initial_handles;
    let holder_updates = spawn_holder_poller();

    'main: loop {
        if shutdown_requested() {
            break 'main;
        }

        // This loop replaces `NSApplication::run`, which would otherwise drain
        // an autorelease pool once per event. Without a pool here, every
        // autoreleased AppKit object from each iteration (events, dates, menu
        // and tooltip strings) lives until the process exits.
        let quit = objc2::rc::autoreleasepool(|_| {
            poll_pending_enable(&mut state, &tray, &handles);
            poll_pending_install(&mut state, &tray, &handles);

            if poll_stop_conditions(&mut state) {
                state.set_icon(&tray);
            } else if state.is_on() || state.is_enabling() || state.is_installing() {
                state.update_tooltip(&tray);
            }

            while let Ok(event) = menu_events.try_recv() {
                if event.id == handles.wait_for_apps_id {
                    if let Some(window) = wait_window.as_ref() {
                        window.bring_to_front();
                    } else {
                        let selected = state.menu_snapshot().wait_for_apps;
                        wait_window = Some(wait_window::open(mtm, &selected, wait_tx.clone()));
                    }
                    continue;
                }

                match handle_menu_event(&event.id, &handles, &mut state, &tray) {
                    MenuAction::Quit => return true,
                    MenuAction::Handled | MenuAction::Unhandled => {}
                }
            }

            // Apply the picker's result once it closes (see `wait_tx` above).
            while let Ok(msg) = wait_rx.try_recv() {
                match msg {
                    WaitWindowMsg::Apply(targets) => {
                        if let Err(e) = state.set_wait_for_apps(targets) {
                            eprintln!("{e}");
                            // The picker window has already closed and the menu
                            // reverts to the old selection on rebuild — without
                            // this the user's choice vanishes with no visible
                            // explanation (under the LaunchAgent, launchd
                            // discards stderr).
                            state.show_error_tooltip(&tray, &e.to_string());
                        } else if state.is_on() {
                            state.invalidate_tooltip();
                            state.update_tooltip(&tray);
                        }
                        // Rebuild so the "(N selected)" label updates.
                        handles = install_menu(&tray, &state.menu_snapshot());
                    }
                    // Cancel: discard without touching config; the run loop only
                    // needs to drop its handle so the window can be reopened.
                    WaitWindowMsg::Cancel => {}
                }
                wait_window = None;
            }

            while let Ok(event) = tray_events.try_recv() {
                // Toggle on mouse-down: native menu bar items respond at press
                // time, so waiting for mouse-up reads as lag.
                if let TrayIconEvent::Click {
                    button: tray_icon::MouseButton::Left,
                    button_state: tray_icon::MouseButtonState::Down,
                    ..
                } = event
                {
                    // While the watcher is upgrading someone else's assertion, "off"
                    // is ambiguous — ask instead of toggling. An upgrade with no
                    // named holder has nothing to ask about, so it keeps toggling.
                    let upgraded_apps = state.upgrading_apps();
                    if state.is_upgrading() && !upgraded_apps.is_empty() {
                        handle_upgrade_click(mtm, &mut state, &tray, &upgraded_apps);
                        continue;
                    }
                    // The immediate paint must show where the click is taking the
                    // session: in particular, a click that cancels an in-flight
                    // enable means OFF, so painting `is_enabling()` as on would
                    // flash the wrong state.
                    let turning_on = !state.is_on() && !state.is_enabling();
                    state.show_icon_state(&tray, turning_on);
                    if turning_on && state.modes().contains(&SleepMode::Entirely) {
                        let _ = tray.set_tooltip(Some("caffeinate2 (enabling Entirely mode…)"));
                        state.invalidate_tooltip();
                    }
                    crate::tray::macos_activation::pump_event_loop(Some(Duration::from_millis(1)));
                    state.toggle();
                    state.set_icon(&tray);
                }
            }

            if let Some(window) = wait_window.as_ref() {
                window.poll_debounce();
            }

            // App launch/quit wakes the loop (so `check_app_watch` runs promptly).
            // If the picker is open, re-scan its list so newly launched or quit
            // programs appear/disappear live.
            if workspace_dirty.swap(false, Ordering::Relaxed)
                && let Some(window) = wait_window.as_ref()
            {
                window.refresh();
            }

            while let Ok(holders) = holder_updates.try_recv() {
                state.set_helper_holders(holders);
            }

            // The watcher changes the menu's structure (the "Upgrading…" entries)
            // outside of any user action, and so does the holder poller; rebuild
            // when either flags a change.
            if state.take_menu_dirty() {
                handles = install_menu(&tray, &state.menu_snapshot());
            }

            // Pending picker work must wake the loop within its own debounce window
            // so `poll_debounce` can fire; otherwise an idle `pump_timeout()` (None)
            // would block until some unrelated event arrives and the list would
            // never update after the user stops typing (or after a launch burst).
            let mut pump_timeout = state.pump_timeout();
            if let Some(pending) = wait_window.as_ref().and_then(WaitWindow::pending_timeout) {
                pump_timeout = Some(pump_timeout.map_or(pending, |timeout| timeout.min(pending)));
            }
            // Never block the pump indefinitely. The SIGINT/SIGTERM handler runs off
            // the main thread, where `wake_event_loop` can only nudge the run loop
            // (it cannot post an NSEvent without a main-thread marker), so a fully
            // blocked `nextEventMatchingMask` would miss shutdown until some
            // unrelated event arrived. Capping the idle wait bounds shutdown latency
            // without busy-looping; non-idle ticks (countdown, polling) already use
            // shorter timeouts, so this only affects the otherwise-infinite case.
            let pump_timeout = pump_timeout.unwrap_or(SHUTDOWN_POLL_INTERVAL);
            crate::tray::macos_activation::pump_event_loop(Some(pump_timeout));
            false
        });
        if quit {
            break 'main;
        }
    }

    state.shutdown();
    Ok(())
}
