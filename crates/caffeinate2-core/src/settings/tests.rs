use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};

use jiff::tz::{Offset, TimeZone};
use proptest::prelude::*;

use super::*;

/// 2026-11-21 21:30 at −06:00.
const NINE_THIRTY: i64 = 1_795_318_200;

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/settings")
        .join(name)
}

fn fixture_text(name: &str) -> String {
    fs::read_to_string(fixture(name)).expect("fixture")
}

/// A fresh directory under the system temp dir; never the real home.
fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "caffeinate2-settings-{}-{name}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("temp dir");
    dir
}

fn utc() -> TimeZone {
    TimeZone::UTC
}

fn central() -> TimeZone {
    TimeZone::fixed(Offset::constant(-6))
}

fn warned_keys(r: &ConfigRead) -> Vec<&str> {
    r.warnings.iter().map(|w| w.key.as_str()).collect()
}

fn rule(program: &str, name: Option<&str>, until: Until) -> IgnoreRule {
    IgnoreRule {
        program: ProgramKey::parse(program).expect("key"),
        name: name.map(str::to_owned),
        until,
    }
}

fn apply1(text: Option<&str>, edit: ConfigEdit) -> String {
    apply(text, &[edit], 0, &utc()).expect("applies")
}

// ── schema and defaults ──

#[test]
fn kind_options_match_the_kind_table() {
    let kinds: Vec<(Opt, Option<Kind>)> = Opt::ALL.iter().map(|&o| (o, o.kind())).collect();
    assert_eq!(
        kinds,
        [
            (Opt::ScreenOn, Some(Kind::IdleDisplaySleep)),
            (Opt::LidClosed, None),
            (Opt::ScreenUnlocked, Some(Kind::UserActive)),
            (Opt::PluggedInOnly, Some(Kind::SystemSleep)),
            (Opt::Disks, Some(Kind::DiskIdle)),
            (Opt::ClickStopsPrograms, None),
            (Opt::LeftClickOpensMenu, None),
        ]
    );
}

#[test]
fn t7_2_the_template_parses_to_the_defaults_with_no_problems() {
    assert_eq!(parse(TEMPLATE), Ok(ConfigRead::default()));
    assert_eq!(
        LidClosedLimits::default(),
        LidClosedLimits {
            battery_floor: Floor::Percent(15),
            sleep_when_hot: true,
            resume: true
        }
    );
    assert_eq!(Floor::Off.percent_or_zero(), 0);
}

#[test]
fn t7_2_a_hand_edited_file_parses_every_key() {
    let r = read(&fixture("valid.toml")).expect("parses");
    assert!(r.warnings.is_empty() && r.unknown_keys.is_empty(), "{r:?}");
    assert_eq!(
        r.config,
        Config {
            recent: vec!["45m".to_owned(), "1h30m".to_owned()],
            options: Options {
                screen_on: true,
                lid_closed: true,
                screen_unlocked: false,
                plugged_in_only: true,
                disks: false,
                click_stops_programs: true,
                left_click_opens_menu: true,
            },
            watch: Watch { enabled: true },
            lid_closed: LidClosedLimits {
                battery_floor: Floor::Percent(30),
                sleep_when_hot: false,
                resume: true
            },
            ignore: vec![
                rule(
                    "app:com.tinyspeck.slackmacgap",
                    Some("Slack"),
                    Until::Always
                ),
                rule("cmd:claude", None, Until::At(NINE_THIRTY)),
            ],
        }
    );
}

#[test]
fn t7_2_battery_floor_is_1_to_100_or_off() {
    for (text, want) in [
        ("1", Floor::Percent(1)),
        ("100", Floor::Percent(100)),
        ("\"off\"", Floor::Off),
    ] {
        let r = parse(&format!("[lid_closed]\nbattery_floor = {text}\n")).expect("parses");
        assert_eq!(r.config.lid_closed.battery_floor, want, "{text}");
        assert!(r.warnings.is_empty(), "{text}");
    }
    for text in ["0", "101", "-1", "15.0", "\"OFF\"", "\"15\"", "true", "300"] {
        let r = parse(&format!("[lid_closed]\nbattery_floor = {text}\n")).expect("parses");
        assert_eq!(
            r.config.lid_closed.battery_floor,
            Floor::Percent(15),
            "{text}"
        );
        assert_eq!(warned_keys(&r), ["lid_closed.battery_floor"], "{text}");
        assert_eq!(r.warnings[0].line, Some(2), "{text}");
    }
}

#[test]
fn t7_2_until_is_always_or_a_time_with_an_offset() {
    let cases = [
        ("\"always\"", Some(Until::Always)),
        (
            "\"2026-11-21T21:30:00-06:00\"",
            Some(Until::At(NINE_THIRTY)),
        ),
        ("\"2026-11-22T03:30:00Z\"", Some(Until::At(NINE_THIRTY))),
        ("\"2026-11-22 03:30:00.999z\"", Some(Until::At(NINE_THIRTY))),
        (
            "\"2024-02-29T12:00:05+05:30\"",
            Some(Until::At(1_709_188_205)),
        ),
        ("2026-11-21T21:30:00-06:00", Some(Until::At(NINE_THIRTY))),
        ("\"2026-11-21T21:30:00\"", None),
        ("2026-11-21T21:30:00", None),
        ("\"2026-11-21\"", None),
        ("\"2026-02-30T00:00:00Z\"", None),
        ("\"Always\"", None),
        ("\"tomorrow\"", None),
        ("1795318200", None),
    ];
    for (text, want) in cases {
        let r = parse(&format!(
            "[[watch.ignore]]\nprogram = \"cmd:x\"\nuntil = {text}\n"
        ))
        .expect("parses");
        assert_eq!(r.config.ignore.first().map(|i| i.until), want, "{text}");
    }
}

#[test]
fn t7_2_an_ignore_rule_applies_while_until_is_in_the_future() {
    let timed = rule("cmd:claude", None, Until::At(NINE_THIRTY));
    assert!(rule("cmd:claude", None, Until::Always).applies(i64::MAX));
    assert!(timed.applies(NINE_THIRTY - 1));
    assert!(!timed.applies(NINE_THIRTY));
}

#[test]
fn t7_3_recent_entries_must_be_custom_durations_and_at_most_two_are_kept() {
    let good = parse("recent = [\"45m\", \"1h30m\", \"2 hours\"]\n").expect("parses");
    assert_eq!(good.config.recent, ["45m", "1h30m"]);
    assert_eq!(good.warnings, []);
    for list in [
        "[\"banana\"]",
        "[\"45\"]",
        "[\"0s\"]",
        "[\"366d\"]",
        "[\"until 17:30\"]",
        "[\"45m\", \"1h\", \"soon\"]",
        "\"45m\"",
    ] {
        let r = parse(&format!("recent = {list}\n")).expect("parses");
        assert_eq!(r.config.recent, Vec::<String>::new(), "{list}");
        assert_eq!(warned_keys(&r), ["recent"], "{list}");
        assert_eq!(r.warnings[0].line, Some(1), "{list}");
    }
}

// ── problems ──

#[test]
fn t7_3_syntax_error_is_an_error_with_its_line() {
    let e = read(&fixture("syntax_error.toml")).expect_err("syntax error");
    assert_eq!(e.line, Some(4));
    assert_ne!(e.msg, "");
    let dup = parse("[lid_closed]\nbattery_floor = 30\n[lid_closed]\n").expect_err("dup");
    assert_eq!(dup.line, Some(3));
}

#[test]
fn t7_3_a_wrong_type_or_value_is_that_keys_default_and_a_warning() {
    let r = read(&fixture("bad_values.toml")).expect("parses");
    assert_eq!(
        warned_keys(&r),
        [
            "recent",
            "options.screen_on",
            "lid_closed.battery_floor",
            "lid_closed.resume"
        ]
    );
    let lines: Vec<_> = r.warnings.iter().map(|w| w.line).collect();
    assert_eq!(lines, [Some(1), Some(4), Some(8), Some(10)]);
    assert_eq!(
        r.warnings[0].error,
        "expected a list of durations, like [\"45m\"]"
    );
    assert_eq!(r.warnings[1].error, "expected true or false");
    let c = r.config;
    assert!(!c.options.screen_on);
    assert!(c.options.lid_closed, "good keys beside a bad one are kept");
    assert_eq!(
        c.lid_closed,
        LidClosedLimits {
            battery_floor: Floor::Percent(15),
            sleep_when_hot: false,
            resume: true
        }
    );
}

#[test]
fn t7_3_a_table_of_the_wrong_type_is_all_defaults_and_one_warning() {
    let r = parse("options = 5\nlid_closed = \"strict\"\nwatch = { ignore = \"none\" }\n")
        .expect("parses");
    assert_eq!(warned_keys(&r), ["options", "lid_closed", "watch.ignore"]);
    assert_eq!(r.config, Config::default());
}

#[test]
fn t7_3_unknown_keys_are_listed() {
    let r = read(&fixture("unknown_keys.toml")).expect("parses");
    assert_eq!(
        r.unknown_keys,
        ["ignored_apps", "theme", "options.colour", "mystery"]
    );
    assert_eq!(r.warnings, []);
    assert!(r.config.options.screen_on);
}

#[test]
fn t7_3_a_missing_file_is_the_defaults_with_no_problems() {
    let dir = temp_dir("missing");
    assert_eq!(read(&dir.join("config.toml")), Ok(ConfigRead::default()));
    // A dangling link reads as no file too.
    symlink(dir.join("gone"), dir.join("link.toml")).expect("symlink");
    assert_eq!(read(&dir.join("link.toml")), Ok(ConfigRead::default()));
}

#[test]
fn t7_3_a_bad_ignore_entry_is_skipped_with_a_warning() {
    let r = read(&fixture("bad_ignore.toml")).expect("parses");
    assert_eq!(
        warned_keys(&r),
        [
            "watch.ignore[1].program",
            "watch.ignore[2].until",
            "watch.ignore[3].until",
            "watch.ignore[4].until",
            "watch.ignore[5].name",
        ]
    );
    assert_eq!(r.warnings[2].error, "missing");
    assert_eq!(r.unknown_keys, ["watch.ignore[4].note"]);
    assert_eq!(
        r.config.ignore,
        [rule("app:com.spotify.client", None, Until::At(NINE_THIRTY))]
    );
}

#[test]
fn t7_3_inline_ignore_entries_parse_too() {
    let r = parse("[watch]\nignore = [{ program = \"cmd:claude\", until = \"always\" }, 3]\n")
        .expect("parses");
    assert_eq!(r.config.ignore, [rule("cmd:claude", None, Until::Always)]);
    assert_eq!(warned_keys(&r), ["watch.ignore[2]"]);
}

#[test]
fn t7_3_a_file_that_is_not_utf8_or_not_a_file_is_an_error() {
    let dir = temp_dir("not-text");
    let path = dir.join("config.toml");
    fs::write(&path, b"[options]\nscreen_on = true\n# caf\xe9\n").expect("write");
    assert_eq!(read(&path).map_err(|e| e.line), Err(Some(3)));
    assert!(read(&dir).is_err());
    let big = dir.join("big.toml");
    fs::write(&big, vec![b'#'; 2 << 20]).expect("write");
    assert!(read(&big).is_err_and(|e| e.msg.contains("1 MiB")));
}

#[test]
fn a_fifo_is_refused_without_blocking() {
    let dir = temp_dir("fifo");
    let fifo = dir.join("config.toml");
    let status = std::process::Command::new("/usr/bin/mkfifo")
        .arg(&fifo)
        .status()
        .expect("mkfifo");
    assert!(status.success());
    assert!(read(&fifo).is_err_and(|e| e.msg == "not a regular file"));
}

#[test]
fn config_path_takes_caff_config_when_set() {
    let default = Path::new("/Users/u/Library/Application Support/caffeinate2/config.toml");
    assert_eq!(config_path_from(None, default), default);
    assert_eq!(config_path_from(Some("".into()), default), default);
    assert_eq!(
        config_path_from(Some("/tmp/c.toml".into()), default),
        Path::new("/tmp/c.toml")
    );
}

// ── writes ──

#[test]
fn t7_4_the_first_write_creates_the_template_with_the_edit() {
    let dir = temp_dir("first-write").join("caffeinate2");
    let path = dir.join("config.toml");
    save(
        &path,
        &[ConfigEdit::SetOption(Opt::ScreenOn, true)],
        0,
        &utc(),
    )
    .expect("saved");
    let want = TEMPLATE.replace(
        "screen_on = false                # Keep Screen On",
        "screen_on = true                 # Keep Screen On",
    );
    assert_eq!(fs::read_to_string(&path).expect("written"), want);
    let mode = |p: &Path| fs::metadata(p).expect("exists").permissions().mode() & 0o777;
    assert_eq!((mode(&dir), mode(&path)), (0o755, 0o644));
    assert_eq!(
        fs::read_dir(&dir).expect("dir").count(),
        1,
        "no temp file left"
    );
}

#[test]
fn t7_4_an_edit_changes_only_its_key() {
    let before = fixture_text("valid.toml");
    let cases = [
        (
            ConfigEdit::SetWatch(false),
            "enabled = true\n",
            "enabled = false\n",
        ),
        (
            ConfigEdit::SetOption(Opt::LidClosed, false),
            "lid_closed = true      #",
            "lid_closed = false     #",
        ),
        (
            ConfigEdit::SetRecent(vec!["2h".to_owned()]),
            "recent = [\"45m\", \"1h30m\"]   #",
            "recent = [\"2h\"]             #",
        ),
        (
            ConfigEdit::SetBatteryFloor(Floor::Percent(25)),
            "battery_floor = 30\n",
            "battery_floor = 25\n",
        ),
        (
            ConfigEdit::SetBatteryFloor(Floor::Off),
            "battery_floor = 30\n",
            "battery_floor = \"off\"\n",
        ),
        (
            ConfigEdit::SetSleepWhenHot(true),
            "sleep_when_hot = false\n",
            "sleep_when_hot = true\n",
        ),
        (
            ConfigEdit::SetResume(false),
            "resume = true\n",
            "resume = false\n",
        ),
    ];
    for (edit, from, to) in cases {
        assert!(before.contains(from), "{from}");
        let after = apply1(Some(&before), edit.clone());
        assert_eq!(after, before.replacen(from, to, 1), "{edit:?}");
    }
}

#[test]
fn t7_4_unknown_keys_and_bad_values_survive_and_the_edited_bad_key_is_replaced() {
    let unknown = fixture_text("unknown_keys.toml");
    let after = apply1(Some(&unknown), ConfigEdit::SetOption(Opt::ScreenOn, false));
    assert_eq!(
        after,
        unknown.replacen("screen_on = true", "screen_on = false", 1)
    );

    let bad = fixture_text("bad_values.toml");
    let after = apply1(Some(&bad), ConfigEdit::SetOption(Opt::ScreenOn, true));
    assert_eq!(
        after,
        bad.replacen("screen_on = \"yes\"", "screen_on = true", 1)
    );

    let after = apply1(
        Some("options = 5\n"),
        ConfigEdit::SetOption(Opt::Disks, true),
    );
    assert_eq!(
        parse(&after).map(|r| r.config.options.disks),
        Ok(true),
        "{after}"
    );
}

#[test]
fn t7_4_nothing_is_written_while_the_file_does_not_parse() {
    let dir = temp_dir("blocked");
    let path = dir.join("config.toml");
    let broken = fixture_text("syntax_error.toml");
    fs::write(&path, &broken).expect("write");
    for edit in [
        ConfigEdit::SetOption(Opt::ScreenOn, true),
        ConfigEdit::Ignore(rule("cmd:claude", None, Until::Always)),
    ] {
        let e = save(&path, &[edit], 0, &utc()).expect_err("blocked");
        assert!(
            matches!(e, SaveError::Blocked(Syntax { line: Some(4), .. })),
            "{e:?}"
        );
    }
    assert_eq!(fs::read(&path).expect("still there"), broken.as_bytes());
    assert_eq!(
        fs::read_dir(&dir).expect("dir").count(),
        1,
        "no temp file left"
    );
}

#[test]
fn t7_4_a_chain_of_symlinks_stays_and_a_dangling_one_is_written_through() {
    let dir = temp_dir("symlink");
    let dotfiles = dir.join("dotfiles");
    fs::create_dir(&dotfiles).expect("dir");
    let target = dotfiles.join("config.toml");
    fs::write(&target, "[watch]\nenabled = false\n").expect("write");
    let hop = dir.join("hop.toml");
    symlink(&target, &hop).expect("symlink");
    let link = dir.join("config.toml");
    symlink("hop.toml", &link).expect("relative symlink");

    save(&link, &[ConfigEdit::SetWatch(true)], 0, &utc()).expect("saved");
    for l in [&link, &hop] {
        assert!(
            fs::symlink_metadata(l)
                .expect("link")
                .file_type()
                .is_symlink()
        );
    }
    assert_eq!(
        fs::read_to_string(&target).expect("target"),
        "[watch]\nenabled = true\n"
    );

    // Two hops to a file that does not exist yet: it is created at the end of the chain.
    let gone = dotfiles.join("new.toml");
    let a = dir.join("a.toml");
    let b = dir.join("b.toml");
    symlink(&gone, &b).expect("symlink");
    symlink(&b, &a).expect("symlink");
    save(&a, &[ConfigEdit::SetWatch(true)], 0, &utc()).expect("saved");
    assert!(
        fs::symlink_metadata(&a)
            .expect("a")
            .file_type()
            .is_symlink()
    );
    assert!(
        fs::symlink_metadata(&b)
            .expect("b")
            .file_type()
            .is_symlink()
    );
    assert_eq!(read(&gone).map(|r| r.config.watch.enabled), Ok(true));
    let tmp = fs::read_dir(&dotfiles)
        .expect("dir")
        .filter(|e| e.as_ref().expect("entry").path().extension() == Some("tmp".as_ref()))
        .count();
    assert_eq!(tmp, 0, "no temp file left");
}

#[test]
fn t7_4_reading_back_our_own_write_gives_the_model() {
    let dir = temp_dir("read-back");
    let path = dir.join("config.toml");
    let edits = [
        ConfigEdit::SetOption(Opt::Disks, true),
        ConfigEdit::SetWatch(true),
        ConfigEdit::SetRecent(vec!["45m".to_owned(), "1h30m".to_owned()]),
        ConfigEdit::Ignore(rule("cmd:claude", Some("claude"), Until::At(NINE_THIRTY))),
        ConfigEdit::Ignore(rule("app:com.spotify.client", None, Until::Always)),
    ];
    for edit in &edits {
        save(&path, std::slice::from_ref(edit), 0, &central()).expect("saved");
    }
    let r = read(&path).expect("parses");
    assert!(r.warnings.is_empty() && r.unknown_keys.is_empty(), "{r:?}");
    assert_eq!(
        r.config,
        Config {
            recent: vec!["45m".to_owned(), "1h30m".to_owned()],
            options: Options {
                disks: true,
                ..Options::default()
            },
            watch: Watch { enabled: true },
            lid_closed: LidClosedLimits::default(),
            ignore: vec![
                rule("cmd:claude", Some("claude"), Until::At(NINE_THIRTY)),
                rule("app:com.spotify.client", None, Until::Always),
            ],
        }
    );
    let text = fs::read_to_string(&path).expect("file");
    assert!(text.contains("[[watch.ignore]]\n"), "{text}");
    assert!(
        text.contains("until = \"2026-11-21T21:30:00-06:00\"\n"),
        "{text}"
    );
}

#[test]
fn t7_4_ignore_updates_the_rule_in_place_and_unignore_removes_it() {
    let text = "[[watch.ignore]]\nprogram = \"cmd:claude\"   # agent\nuntil = \"always\"   # forever\n\n\
                [[watch.ignore]]\nprogram = \"cmd:make\"\nuntil = \"always\"\n\n\
                [[watch.ignore]]\nprogram = \"cmd:claude\"\nuntil = \"always\"\n";
    let timed = ConfigEdit::Ignore(rule("cmd:claude", None, Until::At(NINE_THIRTY)));
    let after = apply1(Some(text), timed);
    assert_eq!(
        after,
        "[[watch.ignore]]\nprogram = \"cmd:claude\"   # agent\nuntil = \"2026-11-22T03:30:00Z\" # forever\n\n\
         [[watch.ignore]]\nprogram = \"cmd:make\"\nuntil = \"always\"\n"
    );
    let after = apply1(
        Some(&after),
        ConfigEdit::Unignore(ProgramKey::cmd("claude")),
    );
    // The blank line that separated the entries stays with the one kept.
    assert_eq!(
        after,
        "\n[[watch.ignore]]\nprogram = \"cmd:make\"\nuntil = \"always\"\n"
    );

    // Inline entries stay inline.
    let inline = "[watch]\nignore = [{ program = \"cmd:a\", until = \"always\" }]\n";
    let after = apply1(
        Some(inline),
        ConfigEdit::Ignore(rule("cmd:b", None, Until::Always)),
    );
    assert_eq!(
        parse(&after).map(|r| r.config.ignore.len()),
        Ok(2),
        "{after}"
    );
    assert!(!after.contains("[[watch.ignore]]"), "{after}");
}

#[test]
fn t7_4_expired_rules_are_removed_at_the_next_save_and_bad_entries_kept() {
    let text = format!(
        "{TEMPLATE}\n[[watch.ignore]]\nprogram = \"cmd:claude\"\nuntil = \"2026-11-21T21:30:00-06:00\"\n\n\
         [[watch.ignore]]\nprogram = \"cmd:node\"\nuntil = 2026-11-21T21:30:00-06:00\n\n\
         [[watch.ignore]]\nprogram = \"bad\"\nuntil = \"always\"\n"
    );
    let after = apply(
        Some(&text),
        &[ConfigEdit::SetOption(Opt::ScreenOn, true)],
        NINE_THIRTY,
        &utc(),
    )
    .expect("applies");
    assert!(
        !after.contains("cmd:claude") && !after.contains("cmd:node"),
        "{after}"
    );
    assert!(after.contains("program = \"bad\""), "{after}");
    assert!(after.contains("screen_on = true"), "{after}");
}

#[test]
fn an_until_is_written_in_the_writers_zone() {
    let new_york = TimeZone::get("America/New_York").expect("tzdb");
    let cases = [
        (&utc(), NINE_THIRTY, "2026-11-22T03:30:00Z"),
        (&central(), NINE_THIRTY, "2026-11-21T21:30:00-06:00"),
        (&new_york, 1_782_907_200, "2026-07-01T08:00:00-04:00"),
        (&new_york, NINE_THIRTY, "2026-11-21T22:30:00-05:00"),
    ];
    for (zone, at, want) in cases {
        assert_eq!(local_rfc3339(at, zone), want);
    }
    // An offset with seconds is written as UTC, so the instant stays exact.
    let odd = TimeZone::fixed(Offset::from_seconds(-(6 * 3600 + 30)).expect("offset"));
    assert_eq!(local_rfc3339(NINE_THIRTY, &odd), "2026-11-22T03:30:00Z");
}

/// The hand-edited fixture plus a third rule, for the edit proptest.
const EDITED: &str = concat!(
    include_str!("../../tests/fixtures/settings/valid.toml"),
    "\n# b's\n[[watch.ignore]]\nprogram = \"cmd:b\"\nuntil = \"always\"\n"
);

fn any_edit() -> impl Strategy<Value = ConfigEdit> {
    let key = prop_oneof![Just("cmd:claude"), Just("cmd:b"), Just("app:com.x")]
        .prop_map(|k| ProgramKey::parse(k).expect("key"));
    let until = prop_oneof![
        Just(Until::Always),
        (1_i64..=253_402_207_200).prop_map(Until::At)
    ];
    prop_oneof![
        (0..Opt::ALL.len(), any::<bool>())
            .prop_map(|(i, on)| ConfigEdit::SetOption(Opt::ALL[i], on)),
        any::<bool>().prop_map(ConfigEdit::SetWatch),
        prop::collection::vec("[1-9][0-9]?[hm]", 0..=RECENT_MAX).prop_map(ConfigEdit::SetRecent),
        (key.clone(), prop::option::of("[A-Za-z ]{1,6}"), until).prop_map(
            |(program, name, until)| ConfigEdit::Ignore(IgnoreRule {
                program,
                name,
                until,
            })
        ),
        key.prop_map(ConfigEdit::Unignore),
        prop_oneof![Just(Floor::Off), (1_u8..=100).prop_map(Floor::Percent)]
            .prop_map(ConfigEdit::SetBatteryFloor),
        any::<bool>().prop_map(ConfigEdit::SetSleepWhenHot),
        any::<bool>().prop_map(ConfigEdit::SetResume),
    ]
}

proptest! {
    #[test]
    fn parse_never_panics_on_any_text(text in "\\PC*") {
        let _ = parse(&text);
    }

    #[test]
    fn parse_never_panics_on_a_damaged_template(at in 0..TEMPLATE.len(), junk in "[\\[\\]{}=\"'#,.a-z0-9 \n-]{0,8}") {
        let at = TEMPLATE.floor_char_boundary(at);
        let text = format!("{}{junk}{}", &TEMPLATE[..at], &TEMPLATE[at..]);
        if let Ok(r) = parse(&text) {
            prop_assert!(r.config.recent.len() <= RECENT_MAX);
        }
    }

    #[test]
    fn every_edit_of_a_damaged_file_reparses_with_the_edit_applied(
        at in 0..EDITED.len(),
        junk in "[\\[\\]{}=\"'#,.a-z0-9 \n-]{0,8}",
        edit in any_edit(),
    ) {
        let at = EDITED.floor_char_boundary(at);
        let text = format!("{}{junk}{}", &EDITED[..at], &EDITED[at..]);
        let after = apply(Some(&text), std::slice::from_ref(&edit), 0, &central());
        prop_assert_eq!(after.is_ok(), parse(&text).is_ok());
        let Ok(after) = after else { return Ok(()) };
        let c = parse(&after).map_err(|e| TestCaseError::fail(format!("{e:?}\n{after}")))?.config;
        match &edit {
            ConfigEdit::SetOption(opt, on) => prop_assert_eq!(c.options.get(*opt), *on),
            ConfigEdit::SetWatch(on) => prop_assert_eq!(c.watch.enabled, *on),
            ConfigEdit::SetRecent(r) => prop_assert_eq!(&c.recent, r),
            ConfigEdit::Ignore(r) => {
                let found: Vec<_> = c.ignore.iter().filter(|i| i.program == r.program).collect();
                prop_assert_eq!(found.len(), 1, "{}", after);
                prop_assert_eq!(found[0].until, r.until);
            }
            ConfigEdit::Unignore(k) => prop_assert!(c.ignore.iter().all(|i| &i.program != k)),
            ConfigEdit::SetBatteryFloor(f) => prop_assert_eq!(c.lid_closed.battery_floor, *f),
            ConfigEdit::SetSleepWhenHot(on) => prop_assert_eq!(c.lid_closed.sleep_when_hot, *on),
            ConfigEdit::SetResume(on) => prop_assert_eq!(c.lid_closed.resume, *on),
        }
    }

    #[test]
    fn an_until_we_write_reads_back_as_the_same_second(
        unix in 0_i64..=253_402_207_200,
        offset in -86_399_i32..=86_399,
    ) {
        let zone = TimeZone::fixed(Offset::from_seconds(offset).map_err(|e| TestCaseError::fail(e.to_string()))?);
        let written = local_rfc3339(unix, &zone);
        let text = format!("[[watch.ignore]]\nprogram = \"cmd:x\"\nuntil = \"{written}\"\n");
        let read = parse(&text).map_err(|e| TestCaseError::fail(e.msg))?;
        prop_assert_eq!(read.config.ignore.first().map(|r| r.until), Some(Until::At(unix)), "{}", written);
    }
}

// `caff config get`: every key reads back as TOML writes it.
#[test]
fn every_key_has_a_value() {
    let config = Config::default();
    for key in KEYS {
        assert!(value_of(&config, key).is_some(), "{key}");
    }
    assert_eq!(
        value_of(&config, "lid_closed.battery_floor").as_deref(),
        Some("15")
    );
    assert_eq!(
        value_of(&config, "options.screen_on").as_deref(),
        Some("false")
    );
    assert_eq!(value_of(&config, "recent"), None);
    assert_eq!(value_of(&config, "options.bogus"), None);
}

// `caff config set`: a bare word is a string, a TOML literal its type; the comment stays, a bad
// value or key writes nothing.
#[test]
fn set_one_key_in_place() {
    let text = with_value(None, "lid_closed.battery_floor", "off").unwrap();
    let read = parse(&text).unwrap();
    assert_eq!(read.config.lid_closed.battery_floor, Floor::Off);
    assert!(text.contains("battery_floor = \"off\""), "{text}");
    assert!(text.contains("# 1 to 100, or \"off\""), "{text}");
    let text = with_value(Some(&text), "lid_closed.battery_floor", "20").unwrap();
    assert_eq!(
        parse(&text).unwrap().config.lid_closed.battery_floor,
        Floor::Percent(20)
    );
    let text = with_value(Some("[options]\n"), "options.disks", "true").unwrap();
    assert!(parse(&text).unwrap().config.options.disks);
    assert!(matches!(
        with_value(None, "lid_closed.battery_floor", "300"),
        Err(SetError::BadValue(_))
    ));
    assert!(matches!(
        with_value(None, "options.disks", "yes"),
        Err(SetError::BadValue(_))
    ));
    assert!(matches!(
        with_value(None, "recent", "[]"),
        Err(SetError::UnknownKey)
    ));
    assert!(matches!(
        with_value(Some("[options\n"), "options.disks", "true"),
        Err(SetError::Blocked(_))
    ));
}

#[test]
fn set_value_and_init_write_the_file() {
    let dir = temp_dir("set_value");
    let path = dir.join("config.toml");
    assert!(init(&path).unwrap());
    assert!(!init(&path).unwrap(), "an existing file is left alone");
    set_value(&path, "lid_closed.resume", "true").unwrap();
    let read = read(&path).unwrap();
    assert!(read.config.lid_closed.resume);
    assert_eq!(read.warnings, Vec::new());
}
