//! The tray renderer test, `harness = false` so it owns the main thread: builds `NSMenu`s from
//! fixture `View`s and asserts titles, subtitles, states and submenus (S-1-S-8).
//!
//! The views come from the reducer driven into the numbered menu states (M1-M13, as in the view
//! snapshots); the expected text is each state's mockup. No status item is created, so nothing
//! appears in the menu bar. In AppKit an unticked checkbox row and a plain row are the same
//! (state off), so the read-back writes `[x]` for a ticked row and nothing for the rest; the
//! mockups below leave `[ ]` out for that reason.

use std::fmt::Write as _;
use std::path::PathBuf;
use std::time::Duration;

use block2::RcBlock;
use caffeinate2_core::attribution::{AppBundle, Attribution, ProgramKey, Via};
use caffeinate2_core::settings;
use caffeinate2_ipc::client::{HoldEvent, Verdict};
use caffeinate2_tray::appkit::about::About;
use caffeinate2_tray::appkit::menu::{self, Renderer};
use caffeinate2_tray::appkit::notify::Notifier;
use caffeinate2_tray::appkit::popover::{Custom, Prompt};
use caffeinate2_tray::appkit::{ffi, icon};
use caffeinate2_tray::core::{
    Ask, Badge, CUSTOM_LABEL, Cmd, Event, HoldUpdate, Icon, Item, Model, Now, Preview, System,
    Timestamp, View, ask_label, custom_button, custom_placeholder, diagnostics, floor_button,
    floor_placeholder, update, view,
};
use libcaff::Kind;
use objc2::MainThreadMarker;
use objc2::rc::Retained;
use objc2_app_kit::{NSAppearance, NSBitmapImageRep, NSImage, NSMenu, NSMenuItem};
use objc2_foundation::{NSInteger, NSPoint, NSRect, NSSize, NSString};

/// 2026-11-22 20:05 UTC, 14:05 at −06:00.
const BASE: u64 = 1_795_377_900;
const OFFSET: i32 = -6 * 3600;

fn t(s: u64) -> Now {
    Now {
        awake: Duration::from_secs(s),
        cont: Duration::from_secs(s),
        wall: Timestamp(Duration::from_secs(BASE + s)),
    }
}

/// A started model with the settings `text` and the helper's `verdict`.
fn started(text: &str, verdict: Verdict, sys: System) -> Model {
    let mut m = Model::default();
    update(
        &mut m,
        Event::Started {
            config: settings::parse(text),
            login_item: false,
            show_login_item: true,
            sys,
            settings_path: PathBuf::from("/tmp/config.toml"),
            zone: jiff::tz::TimeZone::fixed(
                jiff::tz::Offset::from_seconds(OFFSET).expect("offset"),
            ),
            clock12: false,
        },
        t(0),
    );
    update(&mut m, Event::HelperProbed(verdict), t(0));
    m
}

/// Applies `e`, then makes every hold it opens Active, as a healthy helper would.
fn run(m: &mut Model, e: Event, now: Now) {
    let fx = update(m, e, now);
    for effect in fx {
        if let caffeinate2_tray::core::Effect::HoldOpen { key, .. } = effect {
            update(
                m,
                Event::Hold(key, HoldUpdate::Event(HoldEvent::Active)),
                now,
            );
        }
    }
}

fn holder(name: &str, bundle_id: Option<&str>, pid: i32) -> (Attribution, Kind) {
    let (key, app) = match bundle_id {
        Some(id) => (
            ProgramKey::app(id),
            Some(AppBundle::new(
                format!("/Applications/{name}.app"),
                name,
                Some(id.to_owned()),
            )),
        ),
        None => (ProgramKey::cmd(name), None),
    };
    let who = Attribution {
        subject: pid,
        key,
        name: name.to_owned(),
        app,
        path: None,
        via: Via::Itself,
        system: false,
    };
    (who, Kind::IdleSystemSleep)
}

fn polled(m: &Model, holders: Vec<(Attribution, Kind)>) -> Event {
    Event::Polled {
        sys: m.sys,
        holders: Some(holders),
    }
}

fn render(mtm: MainThreadMarker, r: &mut Renderer, v: &View) -> Retained<NSMenu> {
    let menu = NSMenu::new(mtm);
    r.render(mtm, &menu, &v.menu, None);
    menu
}

fn state(item: &NSMenuItem) -> NSInteger {
    item.state()
}

fn same(a: &NSMenuItem, b: &NSMenuItem) -> bool {
    std::ptr::eq(a, b)
}

fn items(menu: &NSMenu) -> Vec<Retained<NSMenuItem>> {
    (0..menu.numberOfItems())
        .filter_map(|i| menu.itemAtIndex(i))
        .collect()
}

/// The menu read back from AppKit, one line per row, submenus below their row when the row's
/// title is in `expand`.
fn dump(menu: &NSMenu, expand: &[&str]) -> String {
    let mut out = String::new();
    dump_into(menu, expand, "", &mut out);
    out
}

fn dump_into(menu: &NSMenu, expand: &[&str], indent: &str, out: &mut String) {
    for item in items(menu) {
        if item.isSeparatorItem() {
            out.push_str(indent);
            out.push_str("───\n");
            continue;
        }
        let title = item.title().to_string();
        if item.isSectionHeader() {
            let _ = writeln!(out, "{indent}(H) {title}");
            continue;
        }
        let mut line = String::new();
        if state(&item) == 1 {
            line.push_str("[x] ");
        }
        if let Some(image) = item.image() {
            let symbol = image.isTemplate();
            line.push_str(if symbol { "⚠ " } else { "{icon} " });
        }
        line.push_str(&title);
        if item.hasSubmenu() {
            line.push_str(" ▸");
        }
        let key = item.keyEquivalent().to_string();
        if !key.is_empty() {
            let _ = write!(line, " ⌘{}", key.to_uppercase());
        }
        if !item.isEnabled() {
            line.push_str(" (disabled)");
        }
        if let Some(sub) = item.subtitle() {
            let _ = write!(line, " » {sub}");
        }
        let _ = writeln!(out, "{indent}{line}");
        if let Some(sub) = item.submenu()
            && expand.contains(&title.as_str())
        {
            dump_into(&sub, expand, &format!("{indent}  │ "), out);
        }
    }
}

fn check(name: &str, got: &str, want: &str) {
    assert_eq!(
        got, want,
        "{name}: the rendered menu differs from tray.md §6.2"
    );
}

/// S-1: M1, a fresh install: headers, separators, titles, subtitles, submenu markers and ⌘Q.
fn s1_m1_off_fresh_install(mtm: MainThreadMarker) {
    let m = started("", Verdict::NotInstalled, System::default());
    let menu = render(mtm, &mut Renderer::new(), &view(&m, t(0)));
    check(
        "S-1",
        &dump(&menu, &[]),
        "\
(H) Mac sleeps normally
───
Keep Awake » Until you stop it
Keep Awake For ▸
───
Keep Screen On
Lid-Closed Mode » Needs the helper
Lid-Closed Safety ▸
More Options ▸
───
(H) App Watcher
Watch Active Apps » Apps keeping your Mac awake get Lid-Closed Mode
───
Start at Login
Left-Click Opens Menu
───
About caffeinate2 1.0.0
Quit caffeinate2 ⌘Q
",
    );
}

/// S-2: M3, a timed session with lid-closed mode: ticked state, the countdown subtitle and the
/// Quit subtitle; the Change Time submenu with Until Stopped on top.
fn s2_m3_on_timed_lid_closed(mtm: MainThreadMarker) {
    let sys = System {
        sleep_disabled: true,
        ..System::default()
    };
    let mut m = started("[options]\nlid_closed = true\n", Verdict::Current, sys);
    run(
        &mut m,
        Event::Command(Cmd::StartFor(Some(Duration::from_mins(85)))),
        t(0),
    );
    let now = t(43 * 60);
    let v = view(&m, now);
    assert_eq!(v.title, "42m", "S-2: the countdown title (§6.3)");
    let menu = render(mtm, &mut Renderer::new(), &v);
    check(
        "S-2",
        &dump(&menu, &["Change Time"]),
        "\
(H) Keeping your Mac awake, even with the lid closed
───
Stop Keeping Awake » 42 min left, until 15:30
Change Time ▸
  │ Until Stopped
  │ 15 Minutes
  │ 30 Minutes
  │ 1 Hour
  │ 2 Hours
  │ 4 Hours
  │ 8 Hours
  │ ───
  │ Custom…
───
Keep Screen On
[x] Lid-Closed Mode
Lid-Closed Safety ▸
More Options ▸
───
(H) App Watcher
Watch Active Apps » Apps keeping your Mac awake get Lid-Closed Mode
───
Start at Login
Left-Click Opens Menu
───
About caffeinate2 1.0.0
Quit caffeinate2 ⌘Q » Your Mac can sleep again
",
    );
}

/// S-3: states in submenus: More Options with one option ticked, and Keep Awake For with a
/// recent custom value.
fn s3_more_options_and_presets(mtm: MainThreadMarker) {
    let mut m = started(
        "recent = [\"45m\"]\n[options]\nscreen_unlocked = true\n",
        Verdict::Current,
        System::default(),
    );
    run(&mut m, Event::Tick, t(0));
    let menu = render(mtm, &mut Renderer::new(), &view(&m, t(0)));
    let text = dump(&menu, &["More Options", "Keep Awake For"]);
    let more = "\
More Options ▸
  │ [x] Keep Screen Unlocked » Acts as if you're using the Mac
  │ Only When Plugged In » On battery, your Mac sleeps normally
  │ Keep Disks Spinning » Rarely needed with SSDs
  │ ───
  │ Open Settings File
";
    let presets = "\
Keep Awake For ▸
  │ 15 Minutes
  │ 30 Minutes
  │ 1 Hour
  │ 2 Hours
  │ 4 Hours
  │ 8 Hours
  │ ───
  │ 45m
  │ Custom…
";
    assert!(text.contains(more), "S-3: More Options\n{text}");
    assert!(text.contains(presets), "S-3: Keep Awake For\n{text}");
}

/// S-4: program rows: app icons, subtitles, the ignore submenu, and Ignored Programs (M5, M6).
fn s4_program_rows_and_submenus(mtm: MainThreadMarker) {
    let mut m = started(
        "[watch]\nenabled = true\n\n[[watch.ignore]]\nprogram = \"app:com.tinyspeck.slackmacgap\"\nname = \"Slack\"\nuntil = \"always\"\n",
        Verdict::Current,
        System::default(),
    );
    let ps = vec![
        holder("claude", None, 100),
        holder("Codex", Some("com.openai.codex"), 101),
    ];
    // claude's episode starts first, so it is listed first.
    let e = polled(&m, ps[..1].to_vec());
    run(&mut m, e, t(0));
    let e = polled(&m, ps.clone());
    run(&mut m, e, t(60));
    let e = polled(&m, ps);
    run(&mut m, e, t(70 * 60));
    let menu = render(mtm, &mut Renderer::new(), &view(&m, t(70 * 60)));
    let text = dump(&menu, &["claude", "Ignored Programs"]);
    let want = "\
(H) App Watcher
[x] Watch Active Apps » Apps keeping your Mac awake get Lid-Closed Mode
claude ▸ » In Lid-Closed Mode · 1 h 10 min
  │ (H) Ignore
  │ This Time
  │ For 1 Hour
  │ For 8 Hours
  │ Always
{icon} Codex ▸ » In Lid-Closed Mode · 1 h 9 min
Ignored Programs ▸
  │ (H) Click to stop ignoring
  │ {icon} Slack » Always ignored
";
    assert!(text.contains(want), "S-4: program rows\n{text}");
}

/// S-5: ⚠ rows with the symbol image, a disabled row, and the badge-only rows (M8).
fn s5_problem_rows(mtm: MainThreadMarker) {
    let m = started(
        "[watch]\nenabled = true\n",
        Verdict::NotAdmin,
        System::default(),
    );
    let menu = render(mtm, &mut Renderer::new(), &view(&m, t(0)));
    let text = dump(&menu, &[]);
    assert!(
        text.starts_with(
            "(H) Mac sleeps normally\n⚠ Lid-Closed Mode Needs an Administrator Account (disabled)\n───\n"
        ),
        "S-5: the NotAdmin row\n{text}"
    );
    let m = started(
        "[watch]\nenabled = true\n",
        Verdict::NotInstalled,
        System::default(),
    );
    let menu = render(mtm, &mut Renderer::new(), &view(&m, t(0)));
    let text = dump(&menu, &[]);
    assert!(
        text.starts_with(
            "(H) Mac sleeps normally\n⚠ Install Helper… » Needed for Lid-Closed Mode. Asks for your password.\n───\n"
        ),
        "S-5: M8\n{text}"
    );
}

/// S-6: a 40-program menu renders every row, the first eight in the menu and the rest under
/// `32 More ▸`, and a later view updates it in place: rows that stay keep their `NSMenuItem`, a
/// gone one is removed and a new one inserted in order.
fn s6_forty_programs_update_in_place(mtm: MainThreadMarker) {
    let mut m = started(
        "[watch]\nenabled = true\n",
        Verdict::Current,
        System::default(),
    );
    let names: Vec<String> = (0..40).map(|i| format!("tool{i:02}")).collect();
    let all: Vec<_> = (0..40)
        .map(|i| holder(&names[i], None, 1000 + i32::try_from(i).unwrap_or(0)))
        .collect();
    let e = polled(&m, all.clone());
    run(&mut m, e, t(0));
    let mut r: Renderer = Renderer::new();
    let v = view(&m, t(60));
    let menu = render(mtm, &mut r, &v);
    let text = dump(&menu, &["32 More"]);
    for name in &names {
        assert!(
            text.contains(&format!("{name} ▸ » In Lid-Closed Mode · 1 min")),
            "S-6: {name} has its own row"
        );
    }
    let find = |menu: &NSMenu, title: &str| {
        items(menu)
            .into_iter()
            .find(|i| i.title().to_string() == title)
    };
    let quit = find(&menu, "Quit caffeinate2").expect("quit row");
    let kept = find(&menu, "tool05").expect("tool05 row");
    let more = find(&menu, "32 More").expect("the More row");
    let count = menu.numberOfItems();
    let hidden = |m: &NSMenu| {
        find(m, &more.title().to_string())
            .or_else(|| find(m, "31 More"))
            .and_then(|i| i.submenu())
            .map(|s| s.numberOfItems())
    };
    assert_eq!(hidden(&menu), Some(32), "S-6: 40 − 8 under More");

    // tool00 goes quiet (releasing), tool39 disappears after grace; a new program appears.
    let mut later: Vec<_> = all[1..39].to_vec();
    later.push(holder("zeta", None, 2000));
    let e = polled(&m, later.clone());
    run(&mut m, e, t(62));
    let e = polled(&m, later);
    run(&mut m, e, t(73));
    r.render(mtm, &menu, &view(&m, t(73)).menu, None);
    let text = dump(&menu, &["31 More"]);
    assert!(
        same(&quit, &find(&menu, "Quit caffeinate2").expect("quit")),
        "S-6: the Quit row is the same item"
    );
    assert!(
        same(&kept, &find(&menu, "tool05").expect("tool05")),
        "S-6: a kept program row is the same item"
    );
    assert!(
        !text.contains("tool00 ") && !text.contains("tool39 "),
        "S-6: programs gone after grace are removed\n{text}"
    );
    assert!(
        text.contains("zeta ▸ » In Lid-Closed Mode · 1 min"),
        "S-6: inserted"
    );
    assert!(
        same(&more, &find(&menu, "31 More").expect("More")),
        "S-6: the More row is the same item, retitled"
    );
    assert_eq!(
        menu.numberOfItems(),
        count,
        "S-6: still eight rows and More"
    );
    assert_eq!(hidden(&menu), Some(31), "S-6: 40 − 2 + 1 − 8 under More");

    // A row moves when the order changes, and stays the same item.
    let menu2 = NSMenu::new(mtm);
    r.render(mtm, &menu2, &view(&m, t(73)).menu, None);
    let reversed: Vec<Item> = view(&m, t(73)).menu.into_iter().rev().collect();
    let before = find(&menu2, "tool05").expect("row");
    r.render(mtm, &menu2, &reversed, None);
    assert!(same(&before, &find(&menu2, "tool05").expect("row")));
    assert_eq!(
        items(&menu2).last().map(|i| i.isSectionHeader()),
        Some(true),
        "S-6: the reversed menu ends with the status header"
    );
    // Moving only the last row to the top reads back as a fresh render of that order.
    let mut rotated = view(&m, t(73)).menu;
    if let Some(last) = rotated.pop() {
        rotated.insert(0, last);
    }
    r.render(mtm, &menu2, &rotated, None);
    let fresh = NSMenu::new(mtm);
    Renderer::new().render(mtm, &fresh, &rotated, None);
    assert_eq!(dump(&menu2, &[]), dump(&fresh, &[]), "S-6: rotated");
}

/// S-7 (with S-6's in-place rule): a row that goes and comes back gets its image again, a
/// fresh menu rendered with a used renderer gets every image, and a subtitle that goes is
/// cleared in place.
fn s7_returning_rows_keep_images(mtm: MainThreadMarker) {
    let not_installed = started(
        "[watch]\nenabled = true\n",
        Verdict::NotInstalled,
        System::default(),
    );
    let current = started(
        "[watch]\nenabled = true\n",
        Verdict::Current,
        System::default(),
    );
    let install = "⚠ Install Helper… » Needed for Lid-Closed Mode. Asks for your password.\n";
    let mut r: Renderer = Renderer::new();
    let menu = render(mtm, &mut r, &view(&not_installed, t(0)));
    assert!(dump(&menu, &[]).contains(install), "S-7: first render");
    r.render(mtm, &menu, &view(&current, t(0)).menu, None);
    assert!(
        !dump(&menu, &[]).contains("Install Helper"),
        "S-7: row gone"
    );
    r.render(mtm, &menu, &view(&not_installed, t(0)).menu, None);
    let text = dump(&menu, &[]);
    assert!(text.contains(install), "S-7: the returning row's ⚠\n{text}");
    let fresh = render(mtm, &mut r, &view(&not_installed, t(0)));
    let text = dump(&fresh, &[]);
    assert!(text.contains(install), "S-7: a fresh menu's ⚠\n{text}");

    // The Quit row's subtitle shows only during a session (M3), and goes when it ends.
    let sys = System {
        sleep_disabled: true,
        ..System::default()
    };
    let mut m = started("[options]\nlid_closed = true\n", Verdict::Current, sys);
    run(&mut m, Event::Command(Cmd::StartFor(None)), t(0));
    let menu = render(mtm, &mut r, &view(&m, t(1)));
    assert!(
        dump(&menu, &[]).contains("Quit caffeinate2 ⌘Q » Your Mac can sleep again\n"),
        "S-7: Quit subtitle during a session"
    );
    run(&mut m, Event::Command(Cmd::Stop), t(2));
    r.render(mtm, &menu, &view(&m, t(3)).menu, None);
    let text = dump(&menu, &[]);
    assert!(
        text.contains("Quit caffeinate2 ⌘Q\n"),
        "S-7: Quit subtitle cleared in place\n{text}"
    );
}

type Test = fn(MainThreadMarker);

/// S-8: an app icon by bundle id is made through the resolver, once while it is pending, on
/// another thread, and the row gets the icon at the render after the answer; a miss is kept, not
/// asked again.
fn s8_app_ids_resolve_off_the_render(mtm: MainThreadMarker) {
    use std::cell::RefCell;
    use std::rc::Rc;

    let m = started(
        "[watch]\nenabled = true\n\n[[watch.ignore]]\nprogram = \"app:com.apple.calculator\"\nname = \"Calculator\"\nuntil = \"always\"\n\n[[watch.ignore]]\nprogram = \"app:invalid.nothing\"\nname = \"Nothing\"\nuntil = \"always\"\n",
        Verdict::Current,
        System::default(),
    );
    let asked = Rc::new(RefCell::new(Vec::new()));
    let log = Rc::clone(&asked);
    let inbox = menu::Inbox::default();
    let theirs = std::sync::Arc::clone(&inbox);
    let mut r = Renderer::with_resolver(
        Box::new(move |key: String, image| {
            log.borrow_mut().push(key.clone());
            let inbox = std::sync::Arc::clone(&theirs);
            // As the tray's queue does: the lookup and the decode off the main thread.
            std::thread::spawn(move || {
                let bits = menu::app_icon(&image);
                inbox.lock().unwrap().insert(key, bits);
            })
            .join()
            .unwrap();
        }),
        inbox,
    );
    let v = view(&m, t(0));
    let menu = render(mtm, &mut r, &v);
    let row = |menu: &NSMenu, title: &str| {
        let ignored = items(menu)
            .into_iter()
            .find(|i| i.title().to_string() == "Ignored Programs")
            .and_then(|i| i.submenu())
            .expect("the Ignored Programs submenu");
        items(&ignored)
            .into_iter()
            .find(|i| i.title().to_string() == title)
            .expect("the row")
    };
    assert!(row(&menu, "Calculator").image().is_none(), "S-8: pending");
    r.render(mtm, &menu, &v.menu, None);
    assert_eq!(
        *asked.borrow(),
        ["id:com.apple.calculator", "id:invalid.nothing"],
        "S-8: asked once each"
    );
    r.resolved("id:com.apple.calculator");
    r.resolved("id:invalid.nothing");
    r.render(mtm, &menu, &v.menu, None);
    assert!(row(&menu, "Calculator").image().is_some(), "S-8: answered");
    assert!(row(&menu, "Nothing").image().is_none(), "S-8: a miss");
    r.render(mtm, &menu, &v.menu, None);
    assert_eq!(
        asked.borrow().len(),
        2,
        "S-8: a miss waits before it is asked again"
    );
}

/// The alpha and the most saturated channel gap of the pixel `(x, y)` (from the top left).
fn pixel(rep: &NSBitmapImageRep, (col, row): (isize, isize)) -> (f64, f64) {
    let colour = rep.colorAtX_y(col, row).expect("a pixel");
    let channels = [
        colour.redComponent(),
        colour.greenComponent(),
        colour.blueComponent(),
    ];
    let most = channels.iter().copied().fold(0.0, f64::max);
    let least = channels.iter().copied().fold(1.0, f64::min);
    (colour.alphaComponent(), most - least)
}

/// `image` drawn into a bitmap at `scale` in the named appearance.
fn drawn(image: &NSImage, scale: u32, appearance: &str) -> Retained<NSBitmapImageRep> {
    let appearance =
        NSAppearance::appearanceNamed(&NSString::from_str(appearance)).expect("an appearance");
    icon::render(scale, |_| {
        let side = icon::SIZE;
        let draw = RcBlock::new(|| {
            image.drawInRect(NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(side, side)));
        });
        appearance.performAsCurrentDrawingAppearance(&draw);
    })
    .expect("a bitmap")
}

/// S-9: every icon state renders at 1×, 2× and 3× (the cup filled only while awake, the bar only
/// with your session, the dot coloured), and the unbadged ones are templates of exactly those bitmaps. With `CAFF_ICON_DIR`
/// set, each state's 2× rendering is written there as a PNG to look at.
fn s9_icons_render_at_every_scale(_mtm: MainThreadMarker) {
    let out = std::env::var_os("CAFF_ICON_DIR").map(PathBuf::from);
    let icon = |awake, session, badge| Icon {
        awake,
        session,
        badge,
    };
    let states = [
        ("idle", icon(false, false, None)),
        ("awake", icon(true, false, None)),
        ("awake-warning", icon(true, false, Some(Badge::Attention))),
        ("session", icon(true, true, None)),
        (
            "idle-session-warning",
            icon(false, true, Some(Badge::Attention)),
        ),
        ("idle-warning", icon(false, false, Some(Badge::Alert))),
    ];
    for (name, icon) in states {
        let image = icon::image(icon);
        assert_eq!(
            image.isTemplate(),
            icon.badge.is_none(),
            "S-9 {name}: template"
        );
        if icon.badge.is_none() {
            assert_eq!(
                image.representations().count(),
                icon::SCALES.len(),
                "S-9 {name}"
            );
        }
        for scale in icon::SCALES {
            let rep = drawn(&image, scale, "NSAppearanceNameAqua");
            // Tenths of a point, in pixels.
            let px = |tenths: isize| tenths * isize::try_from(scale).expect("scale") / 10;
            assert_eq!(rep.pixelsWide(), px(180), "S-9 {name} @{scale}x");
            // The middle of the cup's body (7.5 pt from the left, 10.7 pt from the top).
            let (body, _) = pixel(&rep, (px(75), px(107)));
            assert_eq!(
                body > 0.7,
                icon.awake,
                "S-9 {name} @{scale}x: body alpha {body}"
            );
            // The middle of the bar (7.5 pt from the left, 16.3 pt from the top): only with
            // your session.
            let (bar, _) = pixel(&rep, (px(75), px(163)));
            assert_eq!(
                bar > 0.5,
                icon.session,
                "S-9 {name} @{scale}x: bar alpha {bar}"
            );
            // The rim's left edge is drawn in every state.
            let (rim, _) = pixel(&rep, (px(39), px(107)));
            assert!(rim > 0.5, "S-9 {name} @{scale}x: rim alpha {rim}");
            // The dot's centre, top right: coloured with a dot, empty without.
            let (alpha, colour) = pixel(&rep, (px(155), px(25)));
            match icon.badge {
                Some(_) => assert!(alpha > 0.9 && colour > 0.4, "S-9 {name} @{scale}x: dot"),
                None => assert!(alpha < 0.1, "S-9 {name} @{scale}x: no dot ({alpha})"),
            }
            // A dot's cup follows the menu bar it is in: dark on light, light on dark.
            if icon.badge.is_some() {
                let dark = drawn(&image, scale, "NSAppearanceNameDarkAqua");
                let light_cup = rep.colorAtX_y(px(39), px(107)).expect("a pixel");
                let dark_cup = dark.colorAtX_y(px(39), px(107)).expect("a pixel");
                assert!(
                    light_cup.redComponent() < 0.3 && dark_cup.redComponent() > 0.7,
                    "S-9 {name} @{scale}x: the cup takes the appearance's label colour"
                );
            }
            if scale == 2
                && let Some(dir) = &out
            {
                std::fs::create_dir_all(dir).expect("icon dir");
                let png = ffi::png(&rep).expect("PNG");
                std::fs::write(dir.join(format!("{name}@2x.png")), png).expect("write PNG");
            }
        }
    }
}

/// S-10: the Custom… popover lays itself out: the field at least 200 pt wide with its button
/// beside it, everything inside the margins, a long preview line cut short rather than widening
/// it, and the button enabled only while the field can be sent.
fn s10_custom_popover_layout(mtm: MainThreadMarker) {
    let custom = Custom::new(mtm, None);
    let prompt = Prompt {
        label: CUSTOM_LABEL,
        placeholder: custom_placeholder(true),
        button: custom_button(false),
    };
    custom.prepare(prompt);
    let (content, field, button, preview) = custom.parts();
    content.layoutSubtreeIfNeeded();
    let size = content.fittingSize();
    let (f, b) = (field.frame(), button.frame());
    assert!(f.size.width >= 200.0, "S-10: field width {}", f.size.width);
    assert!(
        b.origin.x >= f.origin.x + f.size.width,
        "S-10: the button is right of the field"
    );
    assert!(
        b.origin.x + b.size.width <= size.width - 11.0,
        "S-10: the button sits inside the margin ({} of {})",
        b.origin.x + b.size.width,
        size.width
    );
    assert_eq!(button.title().to_string(), "Start");
    assert_eq!(
        field.placeholderString().map(|p| p.to_string()).as_deref(),
        Some("45m, 1h 30m, 5:30pm")
    );
    assert!(!button.isEnabled(), "S-10: nothing to send yet");
    let long = Preview {
        text: "Until 5:30 PM tomorrow, which is a very long way off and keeps going".to_owned(),
        error: false,
    };
    custom.set_preview(Some(&long), true);
    content.layoutSubtreeIfNeeded();
    assert!(button.isEnabled(), "S-10: a field that can be sent");
    assert!(
        (content.fittingSize().width - size.width).abs() < 0.5,
        "S-10: a long preview does not widen the popover"
    );
    assert!(
        preview.frame().size.width <= size.width,
        "S-10: the preview fits"
    );
    // The same popover asks for a battery floor, from a clean field.
    custom.prepare(Prompt {
        label: ask_label(Ask::Floor),
        placeholder: floor_placeholder(),
        button: floor_button(),
    });
    assert_eq!(button.title().to_string(), "Set");
    assert_eq!(field.stringValue().to_string(), "");
    assert!(!button.isEnabled(), "S-10: a fresh field cannot be sent");
}

/// S-11: a bare binary (this test) is not the app bundle: notifications are dropped without
/// touching `UNUserNotificationCenter`, which would raise there.
fn s11_notifications_outside_the_app_are_dropped(_mtm: MainThreadMarker) {
    let mut notifier = Notifier::new();
    notifier.post("Keep Awake Ended", "The time you set is up.");
    assert!(!caffeinate2_tray::appkit::service::in_app_bundle());
}

/// S-12: the About window lays out its headline, the diagnostics and both buttons inside its
/// margins, wraps long lines instead of widening, and grows with more text.
fn s12_about_window_layout(mtm: MainThreadMarker) {
    let about = About::new(mtm, None);
    let m = started("", Verdict::Current, System::default());
    let text = diagnostics(&m, t(0), "Version 26.2");
    about.set_text(&text);
    let (panel, content, body, copy, github) = about.parts();
    assert_eq!(panel.title().to_string(), "About caffeinate2");
    assert_eq!(copy.title().to_string(), "Copy Diagnostics");
    assert_eq!(github.title().to_string(), "Open GitHub Page");
    let shown = body.stringValue().to_string();
    assert!(
        shown.starts_with("Build: "),
        "S-12: the headline is not repeated\n{shown}"
    );
    assert!(shown.contains("Helper: Current"), "{shown}");
    let size = content.fittingSize();
    assert!(
        size.width <= 440.0 + 2.0 * 20.0 + 1.0,
        "S-12: width {}",
        size.width
    );
    content.setFrameSize(size);
    content.layoutSubtreeIfNeeded();
    for view in [copy, github] {
        let f = view.convertRect_toView(view.bounds(), Some(content));
        assert!(
            f.origin.x >= 19.0 && f.origin.x + f.size.width <= size.width - 19.0,
            "S-12: {f:?} inside {size:?}"
        );
    }
    let longer = format!("{text}\nExtra: {}", "word ".repeat(80));
    about.set_text(&longer);
    let grown = content.fittingSize();
    assert!(
        (grown.width - size.width).abs() < 1.0 && grown.height > size.height,
        "S-12: a long line wraps ({size:?} → {grown:?})"
    );
    assert!(!about.is_shown());
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let tests: [(&str, Test); 12] = [
        ("s1_m1_off_fresh_install", s1_m1_off_fresh_install),
        ("s2_m3_on_timed_lid_closed", s2_m3_on_timed_lid_closed),
        ("s3_more_options_and_presets", s3_more_options_and_presets),
        ("s4_program_rows_and_submenus", s4_program_rows_and_submenus),
        ("s5_problem_rows", s5_problem_rows),
        (
            "s6_forty_programs_update_in_place",
            s6_forty_programs_update_in_place,
        ),
        (
            "s7_returning_rows_keep_images",
            s7_returning_rows_keep_images,
        ),
        (
            "s8_app_ids_resolve_off_the_render",
            s8_app_ids_resolve_off_the_render,
        ),
        (
            "s9_icons_render_at_every_scale",
            s9_icons_render_at_every_scale,
        ),
        ("s10_custom_popover_layout", s10_custom_popover_layout),
        (
            "s11_notifications_outside_the_app_are_dropped",
            s11_notifications_outside_the_app_are_dropped,
        ),
        ("s12_about_window_layout", s12_about_window_layout),
    ];
    if args.iter().any(|a| a == "--list") {
        for (name, _) in tests {
            println!("{name}: test");
        }
        return;
    }
    let mtm = MainThreadMarker::new().expect("the test's main runs on the main thread");
    for (name, test) in tests {
        objc2::rc::autoreleasepool(|_| test(mtm));
        println!("test {name} ... ok");
    }
    println!("\ntest result: ok. {} passed", tests.len());
}
