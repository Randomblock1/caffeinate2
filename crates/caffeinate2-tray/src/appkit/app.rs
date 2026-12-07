//! The application object and main loop: `NSApplication` set up as an accessory app, the one
//! Objective-C class of the tray ([`Delegate`]), and delivery of callbacks to the reducer as
//! messages on the main queue.
//!
//! `NSApplication.run` is the only loop: nothing pumps events by hand, and nothing repeats on a
//! timer. The shell's event [`Hub`] (signals, power, thermal and assertion notifications, the
//! settings file, and the one timer the reducer asks for) is a kqueue whose fd a dispatch read
//! source watches on the main queue; the lid's callback and the worker threads reach the main
//! thread with `DispatchQueue::main().exec_async`. Both run while the menu tracks.
//! Every callback body runs inside its own autorelease pool. All state lives in the delegate's
//! ivars, owned by the main thread; messages that arrive while it is busy wait in its inbox and
//! run in order.
//!
//! This is the tray's only file with unsafe code besides `service`: the class definition, the
//! target-action and delegate calls whose objc2 bindings are unsafe because they take an untyped
//! object or selector, the dispatch source, and ending the background activity. Each is wrapped
//! in a safe function here that only accepts a [`Delegate`], which implements every selector it
//! passes.

#![allow(
    unsafe_code,
    reason = "FFI module: listed in crates/unsafe-allowlist.txt"
)]

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, PoisonError};

use block2::RcBlock;
use dispatch2::{
    DispatchObject as _, DispatchQueue, DispatchRetained, DispatchSource, MainThreadBound,
};
use objc2::rc::{Retained, Weak, autoreleasepool};
use objc2::runtime::{AnyObject, NSObject, NSObjectProtocol, ProtocolObject, Sel};
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, Message, define_class, msg_send, sel};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSApplicationDelegate,
    NSApplicationTerminateReply, NSButton, NSControl, NSControlTextEditingDelegate, NSEventType,
    NSMenu, NSMenuDelegate, NSMenuItem, NSPopoverDelegate, NSStatusBarButton, NSStatusItem,
    NSTextField, NSTextFieldDelegate, NSWorkspace, NSWorkspaceDidWakeNotification,
    NSWorkspaceOpenConfiguration, NSWorkspaceWillSleepNotification,
};
use objc2_foundation::{
    NSActivityOptions, NSArray, NSDateFormatter, NSInteger, NSLocale, NSNotification,
    NSProcessInfo, NSString, NSURL, ns_string,
};

use super::about::About;
use super::click::{self, Click};
use super::ffi;
use super::icon::Icons;
use super::menu::{self, Renderer};
use super::notify::Notifier;
use super::popover::{self, Custom, Prompt};
use super::status_item::StatusItem;
use crate::core::{
    Ask, Cmd, Event, Level, Preview, REPOSITORY, ask_label, custom_button, custom_placeholder,
    diagnostics, floor_button, floor_placeholder, floor_preview,
};
use crate::shell::{Hub, Lanes, LiveBackend, LiveHelper, LiveHost, Login, Msg, Post, Shell, Ui};
use caffeinate2_ipc::client::Hold;
use caffeinate2_sys::iokit::ClamshellWatch;
use caffeinate2_sys::paths::{Instance, UserPaths};
use caffeinate2_sys::signpost::Span;

/// What the binary decided before AppKit starts.
#[derive(Debug)]
pub struct Setup {
    pub instance: Instance,
    pub user: UserPaths,
    pub login: Login,
    pub home: Option<PathBuf>,
    /// False for DEV.
    pub show_login_item: bool,
}

/// What quits like the Quit row.
const QUIT_SIGNALS: [i32; 3] = [libc::SIGTERM, libc::SIGINT, libc::SIGHUP];

type TrayShell = Shell<LiveHost, LiveBackend, LiveHelper>;
type TrayMsg = Msg<Hold>;

/// The running app's state, built in `applicationDidFinishLaunching:`.
struct App {
    shell: TrayShell,
    status: StatusItem,
    /// The one root menu, attached to the status item only while it is open.
    menu: Retained<NSMenu>,
    renderer: Renderer,
    icons: Icons,
    custom: Custom,
    about: About,
    /// The system's version string, for the diagnostics.
    os: String,
    notifier: Notifier,
    /// What the popover asks for while it shows.
    ask: Ask,
    menu_open: bool,
    /// The command of every row of the latest view, by row id.
    cmds: HashMap<String, Cmd>,
    hub: Hub,
    /// The read source on the hub's fd; cancelled never, as it lives as long as the process.
    _source: DispatchRetained<DispatchSource>,
    /// The lid's interest notification, while it could be registered.
    _lid: Option<ClamshellWatch>,
    /// Held while App Watcher is on, so the system does not coalesce or nap the tray's wakes.
    activity: Option<Retained<ProtocolObject<dyn NSObjectProtocol>>>,
}

/// The delegate's state. Only the main thread touches it; a `RefCell` is borrowed only for the
/// length of one callback's work and never across a call that runs a nested event loop.
#[derive(Default)]
pub struct Ivars {
    setup: RefCell<Option<Setup>>,
    app: RefCell<Option<App>>,
    inbox: RefCell<VecDeque<TrayMsg>>,
    draining: Cell<bool>,
    terminating: Cell<bool>,
    /// `applicationShouldTerminate:` came while the state was in use and answered later: Quit
    /// runs, and the answer is sent, as soon as it is free.
    quit_later: Cell<bool>,
    /// The click number of the mouse-down that last closed the popover (see
    /// [`click::popover_was_open`]); outside `app`, as AppKit may close it while `app` is in use.
    popover_closed_by: Cell<Option<NSInteger>>,
}

impl std::fmt::Debug for Ivars {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Ivars")
            .field("draining", &self.draining.get())
            .field("terminating", &self.terminating.get())
            .finish_non_exhaustive()
    }
}

define_class!(
    // SAFETY:
    // - NSObject has no subclassing requirements.
    // - `Delegate` does not implement `Drop`; its ivars drop with it.
    #[unsafe(super = NSObject)]
    #[thread_kind = MainThreadOnly]
    #[name = "Caffeinate2TrayDelegate"]
    #[ivars = Ivars]
    /// The tray's one Objective-C class: the application, menu, text-field and popover delegate,
    /// and the target of the status button, the menu rows and the sleep and wake notifications.
    /// One instance lives for the whole process.
    pub struct Delegate;

    // SAFETY: `NSObjectProtocol` has no safety requirements.
    unsafe impl NSObjectProtocol for Delegate {}

    // SAFETY: `NSApplicationDelegate` has no safety requirements; the signatures below are the
    // protocol's.
    unsafe impl NSApplicationDelegate for Delegate {
        #[unsafe(method(applicationDidFinishLaunching:))]
        fn did_finish_launching(&self, _: &NSNotification) {
            autoreleasepool(|_| self.launch());
        }

        /// Logout and the like: everything is released before AppKit exits, here and now rather
        /// than through the inbox, which may be mid-drain further up the stack and would never
        /// run again. While the state is in use further up the stack, the answer waits until it
        /// is free. After our own Quit everything is released already.
        #[unsafe(method(applicationShouldTerminate:))]
        fn should_terminate(&self, _: &NSApplication) -> NSApplicationTerminateReply {
            if self.ivars().terminating.replace(true) {
                return NSApplicationTerminateReply::TerminateNow;
            }
            if autoreleasepool(|_| self.quit_now()) {
                NSApplicationTerminateReply::TerminateNow
            } else {
                self.ivars().quit_later.set(true);
                NSApplicationTerminateReply::TerminateLater
            }
        }
    }

    // SAFETY: `NSMenuDelegate` has no safety requirements; the signatures below are the
    // protocol's.
    unsafe impl NSMenuDelegate for Delegate {
        /// The menu is about to show: it is drawn from a fresh view, and kept current while open.
        #[unsafe(method(menuNeedsUpdate:))]
        fn menu_needs_update(&self, _: &NSMenu) {
            autoreleasepool(|_| {
                self.with_app(|a| {
                    a.menu_open = true;
                    a.render_menu(self);
                });
                self.deliver(Msg::Event(Event::MenuOpened));
            });
        }

        #[unsafe(method(menuDidClose:))]
        fn menu_did_close(&self, _: &NSMenu) {
            autoreleasepool(|_| {
                self.with_app(|a| a.menu_open = false);
                self.deliver(Msg::Event(Event::MenuClosed));
            });
        }
    }

    // SAFETY: `NSControlTextEditingDelegate` has no safety requirements; the signatures below
    // are the protocol's, with the text view (never messaged) as `AnyObject`.
    unsafe impl NSControlTextEditingDelegate for Delegate {
        #[unsafe(method(controlTextDidChange:))]
        fn text_did_change(&self, _: &NSNotification) {
            autoreleasepool(|_| {
                self.with_app(App::update_preview);
            });
        }

        #[unsafe(method(control:textView:doCommandBySelector:))]
        fn do_command(&self, _: &NSControl, _: &AnyObject, command: Sel) -> bool {
            autoreleasepool(|_| self.popover_command(command))
        }
    }

    // SAFETY: `NSTextFieldDelegate` has no safety requirements.
    unsafe impl NSTextFieldDelegate for Delegate {}

    // SAFETY: `NSPopoverDelegate` has no safety requirements; the signature below is the
    // protocol's.
    unsafe impl NSPopoverDelegate for Delegate {
        #[unsafe(method(popoverWillClose:))]
        fn popover_will_close(&self, _: &NSNotification) {
            autoreleasepool(|_| {
                let closed_by = click::click_number(self.mtm(), NSEventType::LeftMouseDown);
                self.ivars().popover_closed_by.set(closed_by);
            });
        }

        #[unsafe(method(popoverDidClose:))]
        fn popover_did_close(&self, _: &NSNotification) {
            autoreleasepool(|_| {
                let mtm = self.mtm();
                self.with_app(|a| a.custom.closed(mtm));
            });
        }
    }

    /// Actions and notifications; each signature is the one its sender uses.
    impl Delegate {
        #[unsafe(method(statusClicked:))]
        fn status_clicked(&self, _: Option<&AnyObject>) {
            autoreleasepool(|_| self.on_status_click());
        }

        /// The Custom… popover's button.
        #[unsafe(method(customConfirm:))]
        fn custom_confirm(&self, _: Option<&AnyObject>) {
            autoreleasepool(|_| self.custom_submit());
        }

        #[unsafe(method(copyDiagnostics:))]
        fn copy_diagnostics(&self, _: Option<&AnyObject>) {
            autoreleasepool(|_| {
                self.with_app(|a| {
                    let text = a.diagnostics();
                    if !ffi::copy_text(&text) {
                        crate::logging::log(Level::Warn, "the pasteboard refused the diagnostics");
                    }
                });
            });
        }

        #[unsafe(method(openRepository:))]
        fn open_repository(&self, _: Option<&AnyObject>) {
            autoreleasepool(|_| open_url(REPOSITORY));
        }

        #[unsafe(method(menuItemClicked:))]
        fn menu_item_clicked(&self, sender: &NSMenuItem) {
            autoreleasepool(|_| {
                let id = menu::id_of(sender);
                let cmd = id.and_then(|id| self.with_app(|a| a.cmds.get(&id).cloned()).flatten());
                if let Some(cmd) = cmd {
                    self.deliver(Msg::Event(Event::Command(cmd)));
                }
            });
        }

        #[unsafe(method(willSleep:))]
        fn will_sleep(&self, _: &NSNotification) {
            autoreleasepool(|_| self.deliver(Msg::Event(Event::WillSleep)));
        }

        #[unsafe(method(didWake:))]
        fn did_wake(&self, _: &NSNotification) {
            autoreleasepool(|_| self.deliver(Msg::Event(Event::DidWake)));
        }
    }
);

/// Runs the menu bar app until it quits. Must run on the main thread.
#[must_use]
pub fn run(setup: Setup) -> ExitCode {
    let Some(mtm) = MainThreadMarker::new() else {
        caffeinate2_sys::log::write_stderr(b"caffeinate2-tray: not on the main thread\n");
        return ExitCode::from(70);
    };
    let app = NSApplication::sharedApplication(mtm);
    // No Dock icon and no menu bar of its own, also as a bare binary without `LSUIElement`.
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
    // Never shown, but where ⌘Z, ⌘X, ⌘C, ⌘V and ⌘A in the Custom… field find their actions.
    app.setMainMenu(Some(&main_menu(mtm)));
    let delegate = Delegate::new(mtm, setup);
    // The application keeps its delegate unretained; `delegate` lives until `run` returns,
    // which it never does (AppKit exits the process).
    app.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
    app.run();
    ExitCode::SUCCESS
}

impl Delegate {
    fn new(mtm: MainThreadMarker, setup: Setup) -> Retained<Delegate> {
        let ivars = Ivars {
            setup: RefCell::new(Some(setup)),
            ..Ivars::default()
        };
        let this = Delegate::alloc(mtm).set_ivars(ivars);
        // SAFETY:
        // Operation: `msg_send![super(this), init]`, NSObject's `- (instancetype)init`.
        // Contract: called once on a freshly allocated instance whose ivars are set; returns the
        // initialised object (+1), which objc2 takes as `Retained`.
        // Evidence: LOCAL FACT: `this` comes straight from `alloc(mtm).set_ivars(..)`; NSObject's
        // `init` cannot fail.
        unsafe { msg_send![super(this), init] }
    }

    /// `applicationDidFinishLaunching:`: builds the status item and starts the reducer.
    fn launch(&self) {
        let mtm = self.mtm();
        let Some(setup) = self.ivars().setup.borrow_mut().take() else {
            return;
        };
        let post = self.post();
        let present = setup.login.present();
        let backend = LiveBackend::new(&setup.instance, setup.login.agent.clone(), setup.home);
        let host = LiveHost::new(setup.login, clock12(), setup.user.login_app.clone());
        let helper = LiveHelper::new(setup.instance, setup.user.sessions.clone());
        let lanes = Lanes::live();
        let shell = Shell::new(
            host,
            backend,
            helper,
            lanes,
            Arc::clone(&post),
            setup.user.config.clone(),
        );
        let weak = Weak::from_retained(&self.retain());
        let show_menu = move || {
            if let Some(this) = weak.load() {
                autoreleasepool(|_| this.open_menu());
            }
        };
        let icons = Icons::new();
        let Some(status) = StatusItem::new(mtm, show_menu) else {
            crate::logging::log(Level::Error, "could not create the status item");
            self.terminate();
            return;
        };
        wire_status_button(status.button(), self);
        let menu = NSMenu::new(mtm);
        menu.setAutoenablesItems(false);
        menu.setDelegate(Some(ProtocolObject::from_ref(self)));
        let custom = Custom::new(mtm, Some(self));
        self.observe_sleep();
        let hub = match Hub::new(setup.user.config.clone(), &QUIT_SIGNALS) {
            Ok(hub) => hub,
            Err(e) => {
                crate::logging::log(Level::Error, &format!("event sources: {e}"));
                self.terminate();
                return;
            }
        };
        for missing in hub.missing() {
            crate::logging::log(
                Level::Warn,
                &format!("no {missing}: changes show on menu open"),
            );
        }
        let source = self.watch_hub(&hub);
        let lid_post = Arc::clone(&post);
        let lid = ClamshellWatch::start(move |change| {
            lid_post(Msg::Event(Event::Lid {
                closed: change.closed,
                causes_sleep: change.causes_sleep,
            }));
        });
        let lid = lid
            .inspect_err(|e| crate::logging::log(Level::Warn, &format!("lid notification: {e}")))
            .ok();
        let app = App {
            shell,
            status,
            menu,
            renderer: {
                let (resolve, inbox) = app_icons(Arc::clone(&post));
                Renderer::with_resolver(resolve, inbox)
            },
            icons,
            custom,
            about: About::new(mtm, Some(self)),
            os: NSProcessInfo::processInfo()
                .operatingSystemVersionString()
                .to_string(),
            notifier: Notifier::new(),
            ask: Ask::Time,
            menu_open: false,
            cmds: HashMap::new(),
            hub,
            _source: source,
            _lid: lid,
            activity: None,
        };
        *self.ivars().app.borrow_mut() = Some(app);
        let exit = self.with_app(|a| {
            let ui = a.shell.start(present, setup.show_login_item);
            a.after(self, ui)
        });
        if exit == Some(true) {
            self.terminate();
        }
    }

    /// Queues a message for the main thread from any thread: `deliver` on the main queue.
    fn post(&self) -> Post<Hold> {
        let this = Arc::new(MainThreadBound::new(self.retain(), self.mtm()));
        Arc::new(move |msg| {
            let this = Arc::clone(&this);
            DispatchQueue::main().exec_async(move || {
                if let Some(mtm) = MainThreadMarker::new() {
                    autoreleasepool(|_| this.get(mtm).deliver(msg));
                }
            });
        })
    }

    /// Runs `f` on the app state, unless it is not built yet or already in use further up the
    /// stack.
    fn with_app<R>(&self, f: impl FnOnce(&mut App) -> R) -> Option<R> {
        let result = {
            let mut slot = self.ivars().app.try_borrow_mut().ok()?;
            slot.as_mut().map(f)
        };
        if self.ivars().quit_later.take() {
            self.quit_now();
            NSApplication::sharedApplication(self.mtm()).replyToApplicationShouldTerminate(true);
        }
        result
    }

    /// Runs Quit at once, bypassing the inbox: the holds are dropped, the worker releases the
    /// local assertions and is waited for. `false` when the state is in use further up the stack
    /// (nothing ran); `true` also when it was never built, as nothing is held then.
    fn quit_now(&self) -> bool {
        let Ok(mut slot) = self.ivars().app.try_borrow_mut() else {
            return false;
        };
        if let Some(a) = slot.as_mut() {
            // The `Ui::Exit` it ends with is AppKit's to carry out now.
            let _ = a.shell.handle(Msg::Event(Event::Quit));
        }
        true
    }

    /// Queues `msg` and, unless a drain is already running further up the stack, handles every
    /// queued message in order.
    fn deliver(&self, msg: TrayMsg) {
        let ivars = self.ivars();
        ivars.inbox.borrow_mut().push_back(msg);
        if ivars.draining.replace(true) {
            return;
        }
        let mut exit = false;
        loop {
            let Some(msg) = ivars.inbox.borrow_mut().pop_front() else {
                break;
            };
            autoreleasepool(|_| {
                let _span = Span::begin(c"tray update");
                exit |= self.with_app(|a| {
                    let ui = a.shell.handle(msg);
                    a.after(self, ui)
                }) == Some(true);
            });
        }
        ivars.draining.set(false);
        if exit {
            self.terminate();
        }
    }

    /// Ends the process after Quit released everything; AppKit calls `exit(0)`. Inside
    /// `applicationShouldTerminate:` AppKit is already terminating, and this does nothing.
    fn terminate(&self) {
        if !self.ivars().terminating.replace(true) {
            NSApplication::sharedApplication(self.mtm()).terminate(None);
        }
    }

    fn on_status_click(&self) {
        let mtm = self.mtm();
        let (shown, left_opens_menu) = self
            .with_app(|a| {
                let options = a.shell.model().config.options;
                (a.custom.is_shown(), options.left_click_opens_menu)
            })
            .unwrap_or_default();
        let this_click = click::click_number(mtm, NSEventType::LeftMouseUp);
        let closed_by = self.ivars().popover_closed_by.take();
        let open = click::popover_was_open(shown, closed_by, this_click);
        match click::route(click::current(mtm), open, left_opens_menu) {
            Click::Toggle => self.deliver(Msg::Event(Event::LeftClick)),
            Click::ClosePopover => {
                self.with_app(|a| a.custom.close());
            }
            Click::Menu => self.open_menu(),
        }
    }

    /// Opens the menu. The state is not borrowed while it is open, so the hub and the workers'
    /// messages keep running and update it in place.
    fn open_menu(&self) {
        let parts = self.with_app(|a| {
            (
                a.status.item().retain(),
                a.status.button().retain(),
                a.menu.clone(),
            )
        });
        if let Some((item, button, menu)) = parts {
            open_menu(&item, &button, &menu);
        }
        self.with_app(|a| a.menu_open = false);
    }

    /// Return and Esc in the Custom… field; `true` when handled.
    fn popover_command(&self, command: Sel) -> bool {
        if command == sel!(insertNewline:) {
            self.custom_submit();
            true
        } else if command == sel!(cancelOperation:) {
            self.with_app(|a| a.custom.close());
            true
        } else {
            false
        }
    }

    /// Return or the button in the Custom… popover: sends the field's command and closes the
    /// popover, or reads out why the field cannot be used.
    fn custom_submit(&self) {
        let cmd = self
            .with_app(|a| {
                let (preview, cmd) = a.evaluate();
                if cmd.is_some() {
                    a.custom.close();
                } else {
                    let why = preview
                        .map_or_else(|| a.custom_prompt().placeholder.to_owned(), |p| p.text);
                    a.custom.announce(&why);
                }
                cmd
            })
            .flatten();
        if let Some(cmd) = cmd {
            self.deliver(Msg::Event(Event::Command(cmd)));
        }
    }

    /// The dispatch read source that drains `hub` on the main queue whenever its kqueue has
    /// events, and hands what it found to the shell.
    fn watch_hub(&self, hub: &Hub) -> DispatchRetained<DispatchSource> {
        let this = MainThreadBound::new(self.retain(), self.mtm());
        let handler = RcBlock::new(move || {
            if let Some(mtm) = MainThreadMarker::new() {
                autoreleasepool(|_| this.get(mtm).on_wake());
            }
        });
        let fd = std::os::fd::AsRawFd::as_raw_fd(&std::os::fd::AsFd::as_fd(hub));
        let handle = usize::try_from(fd).unwrap_or_default();
        // SAFETY:
        // Operation: `dispatch_source_create(DISPATCH_SOURCE_TYPE_READ, fd, 0, main queue)`.
        // Contract (`dispatch/source.h`): the type must be one of the `DISPATCH_SOURCE_TYPE_*`
        // constants; for READ the handle is a file descriptor and the mask must be 0; the fd must
        // stay open while the source is not cancelled.
        // Evidence: LOCAL FACT: the type is the address of libdispatch's
        // `_dispatch_source_type_read`, which is what `DISPATCH_SOURCE_TYPE_READ` expands to; the
        // mask is 0; `handle` is the hub's kqueue fd. The hub lives in `App` for the rest of the
        // process (it is never dropped: `App` is dropped only at exit), and the source is never
        // cancelled.
        let source = unsafe {
            DispatchSource::new(
                (&raw const dispatch2::_dispatch_source_type_read).cast_mut(),
                handle,
                0,
                Some(DispatchQueue::main()),
            )
        };
        // SAFETY:
        // Operation: `dispatch_source_set_event_handler(source, block)`.
        // Contract (`dispatch/source.h`): the block must be a valid block taking no arguments
        // and returning nothing; libdispatch copies it (Block_copy), so it may be released after
        // the call. It runs on the source's target queue.
        // Evidence: TYPE FACT: `handler` is an `RcBlock<dyn Fn()>`, a live heap block of that
        // signature, alive across the call. The closure only reaches the delegate through
        // `MainThreadBound::get`, which needs the main-thread marker it checks for, so it does
        // nothing on any other thread (it runs on the main queue).
        unsafe { source.set_event_handler_with_block(RcBlock::as_ptr(&handler)) };
        source.resume();
        source
    }

    /// The hub's fd is readable: drain it and let the shell act on what woke it.
    fn on_wake(&self) {
        let wakes = self.with_app(|a| a.hub.drain()).unwrap_or_default();
        if !wakes.is_empty() {
            self.deliver(Msg::Wake(wakes));
        }
    }

    /// `NSWorkspaceWillSleepNotification` and `NSWorkspaceDidWakeNotification`.
    fn observe_sleep(&self) {
        let center = NSWorkspace::sharedWorkspace().notificationCenter();
        // SAFETY:
        // Operation: reading the extern statics `NSWorkspaceWillSleepNotification` and
        // `NSWorkspaceDidWakeNotification` (AppKit).
        // Contract: initialised before the read and not written during it.
        // Evidence: DEPENDENCY LEMMA (objc2-app-kit 0.3.2): they are AppKit's `NSString * const`
        // constants, declared `&'static NSNotificationName`, set when AppKit loads, never
        // written.
        let names = unsafe {
            [
                (NSWorkspaceWillSleepNotification, sel!(willSleep:)),
                (NSWorkspaceDidWakeNotification, sel!(didWake:)),
            ]
        };
        for (name, selector) in names {
            // SAFETY:
            // Operation: `-[NSNotificationCenter addObserver:selector:name:object:]`, unsafe
            // because observer and selector are unchecked.
            // Contract: the observer must implement the selector as `- (void)x:(NSNotification
            // *)` and stay alive while observing (the center does not retain it); object may be
            // nil.
            // Evidence: TYPE FACT: `self` is a `Delegate`, whose class implements `willSleep:` and
            // `didWake:` with that signature (`define_class!` above), and its one instance lives
            // for the whole process (`run`).
            unsafe {
                center.addObserver_selector_name_object(self, selector, Some(name), None);
            }
        }
    }
}

/// The main menu of an app without a menu bar: an empty app menu and a standard Edit menu, whose
/// rows have no target, so their actions go to the first responder (the Custom… field's editor).
fn main_menu(mtm: MainThreadMarker) -> Retained<NSMenu> {
    let main = NSMenu::new(mtm);
    let app_item = NSMenuItem::new(mtm);
    app_item.setSubmenu(Some(&NSMenu::new(mtm)));
    main.addItem(&app_item);
    let edit = NSMenu::initWithTitle(NSMenu::alloc(mtm), ns_string!("Edit"));
    let rows = [
        Some(("Undo", sel!(undo:), "z")),
        Some(("Redo", sel!(redo:), "Z")),
        None,
        Some(("Cut", sel!(cut:), "x")),
        Some(("Copy", sel!(copy:), "c")),
        Some(("Paste", sel!(paste:), "v")),
        Some(("Select All", sel!(selectAll:), "a")),
    ];
    for row in rows {
        let item = match row {
            Some((title, action, key)) => edit_item(mtm, title, action, key),
            None => NSMenuItem::separatorItem(mtm),
        };
        edit.addItem(&item);
    }
    let edit_item = NSMenuItem::new(mtm);
    edit_item.setSubmenu(Some(&edit));
    main.addItem(&edit_item);
    main
}

/// One Edit row: `action` with ⌘`key` (an uppercase key adds Shift) and no target.
fn edit_item(mtm: MainThreadMarker, title: &str, action: Sel, key: &str) -> Retained<NSMenuItem> {
    // SAFETY:
    // Operation: `-[NSMenuItem initWithTitle:action:keyEquivalent:]`, unsafe because the
    // selector is unchecked.
    // Contract: the selector must be valid; with no target AppKit sends it down the responder
    // chain to the first object that implements it, as `- (void)x:(id)sender`, and disables the
    // row when none does.
    // Evidence: LOCAL FACT: the callers pass `undo:`, `redo:`, `cut:`, `copy:`, `paste:` and
    // `selectAll:`, the standard edit actions, which NSTextView (a field's editor) and
    // NSResponder's undo support implement with that signature; no target is set.
    unsafe {
        NSMenuItem::initWithTitle_action_keyEquivalent(
            NSMenuItem::alloc(mtm),
            &NSString::from_str(title),
            Some(action),
            &NSString::from_str(key),
        )
    }
}

/// Points the status button's action, sent on left and right mouse-up, at `delegate`.
fn wire_status_button(button: &NSStatusBarButton, delegate: &Delegate) {
    // SAFETY:
    // Operation: `-[NSControl setTarget:]`, unsafe because the target's type is unchecked.
    // Contract: the target must respond to the action and outlive the control's use of it
    // (AppKit does not retain targets).
    // Evidence: TYPE FACT: `delegate` is a `Delegate`, whose class implements `statusClicked:`
    // (`define_class!` above), and its one instance lives for the whole process (`run`).
    unsafe { button.setTarget(Some(delegate)) };
    // SAFETY:
    // Operation: `-[NSControl setAction:]`, unsafe because the selector is unchecked.
    // Contract: the target must implement it as `- (void)x:(id)sender`.
    // Evidence: TYPE FACT: the target set above is a `Delegate`, which implements
    // `statusClicked:` with one object argument and no result.
    unsafe { button.setAction(Some(sel!(statusClicked:))) };
}

/// Points a menu row at `delegate`'s `menuItemClicked:`, or clears its target and action.
pub(super) fn wire_menu_item(item: &NSMenuItem, delegate: Option<&Delegate>) {
    let action = delegate.map(|_| sel!(menuItemClicked:));
    // SAFETY:
    // Operation: `-[NSMenuItem setTarget:]`, unsafe because the target's type is unchecked.
    // Contract: the target must be nil or an object that responds to the item's action, and must
    // stay alive while the item can send it (AppKit does not retain targets).
    // Evidence: TYPE FACT: the target is `None` or a `Delegate`, whose class implements
    // `menuItemClicked:` (`define_class!` above), and its one instance lives for the whole
    // process (`run`). `None` clears the target.
    unsafe { item.setTarget(delegate.map(|d| -> &AnyObject { d })) };
    // SAFETY:
    // Operation: `-[NSMenuItem setAction:]`, unsafe because the selector is unchecked.
    // Contract: the selector must be one the target responds to with the signature
    // `- (void)x:(id)sender`, or NULL.
    // Evidence: LOCAL FACT: the selector is `menuItemClicked:` exactly when the target set above
    // is a `Delegate`, which implements `menuItemClicked:(NSMenuItem *)`; otherwise NULL.
    unsafe { item.setAction(action) };
}

/// What a button outside the menu does: each is one of [`Delegate`]'s action methods.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ButtonAction {
    /// The Custom… popover's Start, Change or Set: `customConfirm:`.
    CustomConfirm,
    /// The About window's Copy Diagnostics: `copyDiagnostics:`.
    CopyDiagnostics,
    /// The About window's link to the project: `openRepository:`.
    OpenRepository,
}

/// Points `button` at `delegate`'s method for `action`.
pub(super) fn wire_button(button: &NSButton, delegate: &Delegate, action: ButtonAction) {
    let selector = match action {
        ButtonAction::CustomConfirm => sel!(customConfirm:),
        ButtonAction::CopyDiagnostics => sel!(copyDiagnostics:),
        ButtonAction::OpenRepository => sel!(openRepository:),
    };
    // SAFETY:
    // Operation: `-[NSControl setTarget:]`, unsafe because the target's type is unchecked.
    // Contract: the target must respond to the action and outlive the control's use of it
    // (AppKit does not retain targets).
    // Evidence: TYPE FACT: `delegate` is a `Delegate`, whose class implements every selector of
    // `ButtonAction` (`define_class!` above), and its one instance lives for the whole process
    // (`run`).
    unsafe { button.setTarget(Some(delegate)) };
    // SAFETY:
    // Operation: `-[NSControl setAction:]`, unsafe because the selector is unchecked.
    // Contract: the target must implement it as `- (void)x:(id)sender`.
    // Evidence: TYPE FACT: the target set above is a `Delegate`, which implements each selector
    // of the match above (`customConfirm:`, `copyDiagnostics:`, `openRepository:`) with one
    // object argument and no result.
    unsafe { button.setAction(Some(selector)) };
}

/// Makes `delegate` the Custom… field's delegate.
pub(super) fn set_field_delegate(field: &NSTextField, delegate: &Delegate) {
    // SAFETY:
    // Operation: `-[NSTextField setDelegate:]`, which objc2 marks unsafe without stating a
    // contract.
    // Contract (AppKit): the delegate conforms to NSTextFieldDelegate with the protocol's
    // signatures; the field keeps it unretained, so it must outlive the field's use of it.
    // Evidence: TYPE FACT: `delegate` is a `Delegate`, which conforms to NSTextFieldDelegate with
    // the protocol's signatures (`define_class!` above), and its one instance lives for the whole
    // process (`run`).
    unsafe { field.setDelegate(Some(ProtocolObject::from_ref(delegate))) };
}

/// Opens `menu` from the status item: attached for this one `performClick:`, which returns when
/// the menu closes, then detached so the next click reaches the button's action again.
fn open_menu(item: &NSStatusItem, button: &NSStatusBarButton, menu: &NSMenu) {
    item.setMenu(Some(menu));
    // SAFETY:
    // Operation: `-[NSControl performClick:]` with a nil sender, unsafe in objc2 because the
    // sender's type is unchecked.
    // Contract: the sender may be nil or any object; the call must be on the main thread.
    // Evidence: LOCAL FACT: the sender is `None` (nil). TYPE FACT: `button` is an
    // `NSStatusBarButton`, a `MainThreadOnly` class, so a `&NSStatusBarButton` exists only on the
    // main thread. With a menu attached, the status item opens the menu and runs its tracking
    // loop inside this call.
    unsafe { button.performClick(None) };
    item.setMenu(None);
}

impl App {
    /// Shows the new state and runs the UI actions; `true` when the app must exit. The menu is
    /// projected and redrawn only while it is open; otherwise only the status item is updated.
    /// Then the timer is set for the reducer's next moment, and the background activity follows
    /// App Watcher.
    fn after(&mut self, delegate: &Delegate, ui: Vec<Ui>) -> bool {
        let mtm = delegate.mtm();
        if self.menu_open {
            self.render_menu(delegate);
        } else {
            let b = self.shell.button();
            self.status
                .apply(b.icon, &b.title, &b.tooltip, &mut self.icons);
        }
        if let Err(e) = self.hub.arm(self.shell.next_wake()) {
            crate::logging::log(Level::Error, &format!("timer: {e}"));
        }
        self.hub.watch_settings();
        self.set_activity(self.shell.model().config.watch.enabled);
        if self.custom.is_shown() {
            self.update_preview();
        }
        if self.about.is_shown() {
            let text = self.diagnostics();
            self.about.set_text(&text);
        }
        let mut exit = false;
        for action in ui {
            match action {
                Ui::ShowCustomPopover(ask) => {
                    self.ask = ask;
                    self.custom
                        .show(mtm, self.status.button(), self.custom_prompt());
                    self.update_preview();
                }
                Ui::Notify { title, body } => self.notifier.post(&title, &body),
                Ui::ShowAbout => {
                    let text = self.diagnostics();
                    self.about.show(mtm, &text);
                }
                Ui::CopyText(text) => {
                    if !ffi::copy_text(&text) {
                        crate::logging::log(Level::Warn, "the pasteboard refused the text");
                    }
                }
                Ui::OpenFile(path) => open_file(&path),
                Ui::OpenUrl(url) => open_url(url),
                Ui::Exit => exit = true,
                Ui::AppIcon { key } => {
                    self.renderer.resolved(&key);
                    if self.menu_open {
                        self.render_menu(delegate);
                    }
                }
            }
        }
        exit
    }

    /// Projects the whole view: the status item, and the menu with the command of each row.
    fn render_menu(&mut self, delegate: &Delegate) {
        let _span = Span::begin(c"tray render");
        let view = self.shell.view();
        self.status
            .apply(view.icon, &view.title, &view.tooltip, &mut self.icons);
        self.cmds = menu::commands(&view.menu);
        self.renderer
            .render(delegate.mtm(), &self.menu, &view.menu, Some(delegate));
    }

    /// Begins or ends the background activity.
    fn set_activity(&mut self, on: bool) {
        let info = NSProcessInfo::processInfo();
        match (on, self.activity.take()) {
            (true, None) => {
                let options = NSActivityOptions::UserInitiatedAllowingIdleSystemSleep;
                let reason = ns_string!("App Watcher keeps programs awake");
                self.activity = Some(info.beginActivityWithOptions_reason(options, reason));
            }
            (false, Some(activity)) => {
                // SAFETY:
                // Operation: `-[NSProcessInfo endActivity:]`, which objc2 marks unsafe without
                // stating a contract.
                // Contract (Foundation): the object must be one `beginActivityWithOptions:reason:`
                // returned, ended at most once.
                // Evidence: LOCAL FACT: `activity` is the token `beginActivity…` returned above,
                // taken out of `self.activity`, so this is its only end.
                unsafe { info.endActivity(&activity) };
            }
            (_, activity) => self.activity = activity,
        }
    }

    /// The About window's text for the model as it is now.
    fn diagnostics(&self) -> String {
        diagnostics(self.shell.model(), self.shell.now(), &self.os)
    }

    fn evaluate(&self) -> (Option<Preview>, Option<Cmd>) {
        let text = self.custom.text();
        if text.trim().is_empty() {
            return (None, None);
        }
        let m = self.shell.model();
        match self.ask {
            Ask::Time => {
                let now = self.shell.now().wall.unix_secs();
                let session_on = m.session.is_some();
                popover::evaluate(&text, now, session_on, &m.zone, m.clock12)
            }
            Ask::Floor => {
                let (preview, cmd) = floor_preview(&text);
                (Some(preview), cmd)
            }
        }
    }

    /// What the popover asks for now.
    fn custom_prompt(&self) -> Prompt {
        let m = self.shell.model();
        match self.ask {
            Ask::Time => Prompt {
                label: ask_label(Ask::Time),
                placeholder: custom_placeholder(m.clock12),
                button: custom_button(m.session.is_some()),
            },
            Ask::Floor => Prompt {
                label: ask_label(Ask::Floor),
                placeholder: floor_placeholder(),
                button: floor_button(),
            },
        }
    }

    fn update_preview(&mut self) {
        let (preview, cmd) = self.evaluate();
        self.custom.set_preview(preview.as_ref(), cmd.is_some());
    }
}

/// Whether the user's locale shows times on the 12-hour clock: its preferred hour format (the
/// `j` template) has a day period.
fn clock12() -> bool {
    let locale = NSLocale::currentLocale();
    NSDateFormatter::dateFormatFromTemplate_options_locale(ns_string!("j"), 0, Some(&locale))
        .is_some_and(|f| f.to_string().contains('a'))
}

/// Makes app icons on a serial queue of its own (Launch Services and Icon Services can be slow),
/// leaving each in the inbox and answering with `Ui::AppIcon` on the main queue.
fn app_icons(post: Post<Hold>) -> (menu::Resolve, menu::Inbox) {
    let queue = DispatchQueue::new("com.randomblock1.caffeinate2.tray.icons", None);
    let inbox = menu::Inbox::default();
    let theirs = Arc::clone(&inbox);
    let resolve: menu::Resolve = Box::new(move |key, image| {
        let (post, inbox) = (Arc::clone(&post), Arc::clone(&theirs));
        queue.exec_async(move || {
            let bits = autoreleasepool(|_| menu::app_icon(&image));
            inbox
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(key.clone(), bits);
            post(Msg::Ui(Ui::AppIcon { key }));
        });
    });
    (resolve, inbox)
}

/// Open Settings File: the shell has created a missing file from the template already.
/// Opens the file in the app that handles its type, or in `TextEdit` when none does: a fresh Mac
/// has no app for `.toml`, and `openURL:` would then fail without a word.
fn open_file(path: &Path) {
    let url = NSURL::fileURLWithPath(&NSString::from_str(&path.to_string_lossy()));
    let workspace = NSWorkspace::sharedWorkspace();
    if workspace.URLForApplicationToOpenURL(&url).is_some() {
        workspace.openURL(&url);
        return;
    }
    let Some(text_edit) =
        workspace.URLForApplicationWithBundleIdentifier(ns_string!("com.apple.TextEdit"))
    else {
        crate::logging::log(Level::Error, "no app opens the settings file, nor TextEdit");
        return;
    };
    let config = NSWorkspaceOpenConfiguration::configuration();
    workspace.openURLs_withApplicationAtURL_configuration_completionHandler(
        &NSArray::from_retained_slice(&[url]),
        &text_edit,
        &config,
        None,
    );
}

fn open_url(url: &str) {
    if let Some(url) = NSURL::URLWithString(&NSString::from_str(url)) {
        NSWorkspace::sharedWorkspace().openURL(&url);
    }
}
