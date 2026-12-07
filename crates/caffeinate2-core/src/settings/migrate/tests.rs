//! The fixtures under `tests/fixtures/migrate` are 0.9's own output: `default`, `full` and `disk`
//! are `toml::to_string_pretty` of 0.9's `TrayConfig` (toml 1.1.4, as 0.9 built it), `v1_mode` is
//! the pre-v3 single `mode`, and `hand_edited` has keys 0.9 never wrote itself.

use std::fs;
use std::path::{Path, PathBuf};

use super::*;
use crate::settings::{self, Config, LidClosedLimits, Options, Watch};

fn fixture(name: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/migrate")
        .join(name);
    fs::read_to_string(path).expect("fixture")
}

fn temp_dir(name: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("caffeinate2-migrate-{}-{name}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("temp dir");
    dir
}

/// Slack and zoom.us are installed; nothing else is.
fn apps(name: &str) -> Option<String> {
    match name {
        "Slack" => Some("com.tinyspeck.slackmacgap".to_owned()),
        "zoom.us" => Some("us.zoom.xos".to_owned()),
        _ => None,
    }
}

/// The config a fixture migrates to.
fn migrated(name: &str) -> Config {
    let (edits, _) = edits(&fixture(name), &apps).expect("parses");
    let text = settings::apply(None, &edits, 0, &TimeZone::UTC).expect("applies");
    let read = settings::parse(&text).expect("reparses");
    assert!(
        read.warnings.is_empty() && read.unknown_keys.is_empty(),
        "{read:?}"
    );
    read.config
}

fn always(program: ProgramKey, name: &str) -> IgnoreRule {
    IgnoreRule {
        program,
        name: Some(name.to_owned()),
        until: Until::Always,
    }
}

#[test]
fn the_default_0_9_file_is_the_1_0_defaults() {
    assert_eq!(migrated("default.toml"), Config::default());
    let (_, summary) = edits(&fixture("default.toml"), &apps).expect("parses");
    assert_eq!(summary, "all defaults");
}

#[test]
fn every_0_9_field_carries_over_or_is_retired() {
    assert_eq!(
        migrated("full.toml"),
        Config {
            recent: vec!["1h".to_owned()],
            options: Options {
                screen_on: true,
                plugged_in_only: true,
                lid_closed: true,
                ..Options::default()
            },
            watch: Watch { enabled: true },
            lid_closed: LidClosedLimits::default(),
            ignore: vec![
                always(ProgramKey::app("com.tinyspeck.slackmacgap"), "Slack"),
                always(ProgramKey::app("us.zoom.xos"), "zoom.us"),
                always(ProgramKey::cmd("claude"), "claude"),
            ],
        }
    );
    let (_, summary) = edits(&fixture("full.toml"), &apps).expect("parses");
    assert_eq!(
        summary,
        "options.screen_on = true, options.lid_closed = true, options.plugged_in_only = true, \
         watch.enabled = true, recent = [\"1h\"], ignored app:com.tinyspeck.slackmacgap, \
         ignored app:us.zoom.xos, ignored cmd:claude, retired wait_for_apps (Safari, ffmpeg)"
    );
}

#[test]
fn modes_and_the_older_single_mode_map_to_options() {
    let disk = migrated("disk.toml").options;
    assert_eq!(
        disk,
        Options {
            disks: true,
            screen_unlocked: true,
            ..Options::default()
        }
    );
    assert!(migrated("v1_mode.toml").options.screen_on);
    let hand = migrated("hand_edited.toml");
    assert!(hand.options.lid_closed && hand.watch.enabled);
    assert_eq!(
        hand.recent,
        Vec::<String>::new(),
        "time_limit_secs = 0 is Off"
    );
    assert_eq!(
        hand.ignore,
        [always(
            ProgramKey::app("com.tinyspeck.slackmacgap"),
            "Slack"
        )]
    );
}

#[test]
fn a_bad_0_9_value_loses_only_itself() {
    let text = "modes = [\"display\", \"warp\"]\nupgrade_external = \"yes\"\nignored_apps = [\"claude\"]\n";
    let (edits, _) = edits(text, &apps).expect("parses");
    assert_eq!(
        edits,
        [ConfigEdit::Ignore(always(
            ProgramKey::cmd("claude"),
            "claude"
        ))]
    );
    assert!(super::edits("modes = [", &apps).is_err());
}

#[test]
fn the_migration_writes_config_toml_archives_tray_toml_and_runs_once() {
    let dir = temp_dir("once");
    let config = dir.join("config.toml");
    let legacy = dir.join("tray.toml");
    fs::write(&legacy, fixture("full.toml")).expect("write");

    let done = migrate(&config, &legacy, &TimeZone::UTC, &apps);
    assert!(matches!(done, Migrated::Done { .. }), "{done:?}");
    let read = settings::read(&config).expect("parses");
    assert!(read.config.options.lid_closed && read.config.watch.enabled);
    assert!(!legacy.exists());
    let archive = dir.join("tray.toml.0.9-migrated");
    assert_eq!(
        fs::read_to_string(&archive).expect("archived"),
        fixture("full.toml")
    );

    // Idempotent: config.toml exists, so a second run (even with a tray.toml back) does nothing.
    let before = fs::read_to_string(&config).expect("read");
    fs::write(&legacy, fixture("disk.toml")).expect("write");
    assert_eq!(
        migrate(&config, &legacy, &TimeZone::UTC, &apps),
        Migrated::Nothing
    );
    assert_eq!(fs::read_to_string(&config).expect("read"), before);
    assert!(legacy.exists());
}

#[test]
fn no_tray_toml_or_a_broken_one_writes_nothing() {
    let dir = temp_dir("nothing");
    let config = dir.join("config.toml");
    let legacy = dir.join("tray.toml");
    assert_eq!(
        migrate(&config, &legacy, &TimeZone::UTC, &apps),
        Migrated::Nothing
    );
    fs::write(&legacy, "modes = [\n").expect("write");
    let failed = migrate(&config, &legacy, &TimeZone::UTC, &apps);
    assert!(matches!(failed, Migrated::Failed(_)), "{failed:?}");
    assert!(!config.exists() && legacy.exists());
}

#[test]
fn an_app_is_found_by_its_bundle_name() {
    let home = temp_dir("apps");
    assert_eq!(app_id_in_folders("No Such App 7f3e", Some(&home)), None);
    assert_eq!(app_id_in_folders("../etc", Some(&home)), None);
    // Every Mac has Safari, outside the home.
    assert_eq!(
        app_id_in_folders("Safari", Some(&home)).as_deref(),
        Some("com.apple.Safari")
    );
}
