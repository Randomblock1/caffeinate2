//! `caff`'s command line as clap types: the run options, the subcommands and their help. Only
//! `caff` reaches this module (the drop-in parses by hand), so release builds of `caffeinate2`
//! link no clap code. [`super::parse`] turns argv into these types and then into a run plan.

use std::ffi::OsString;
use std::path::PathBuf;

use clap::{Args, Parser, Subcommand};
use tracing_subscriber::filter::LevelFilter;

use caffeinate2_core::settings::Floor;

/// What `WHEN` accepts, shown after the option list.
const AFTER_HELP: &str = "\
WHEN is a duration (90, 45s, 10m, 1h30m, 2w, \"1 hour 30 minutes\") or a clock
time (until 17:30, until 5pm). A bare number is seconds. With a command, caff
keeps the Mac awake while it runs, for at most WHEN. To run a program whose
name is a subcommand or looks like a duration, put -- before it.

Lid-Closed Mode (-e) needs the helper (caff helper install). Its safety limits
come from the [lid_closed] table of config.toml (caff config path; CAFF_CONFIG
or --config name another file) unless overridden for the run.

caffeinate2 is the drop-in for caffeinate(8).";

/// `caff`'s arguments.
#[derive(Debug, Parser)]
#[command(
    name = "caff",
    version,
    about = "Keep this Mac awake, even with its lid closed",
    override_usage = "caff [OPTIONS] [WHEN] [--] [COMMAND [ARG]...]\n       caff <SUBCOMMAND> [OPTIONS]",
    after_help = AFTER_HELP,
    disable_help_subcommand = true,
    args_conflicts_with_subcommands = true,
    subcommand_value_name = "SUBCOMMAND",
    subcommand_help_heading = "Subcommands",
    max_term_width = 100
)]
pub struct Cli {
    #[command(flatten)]
    pub global: Global,
    #[command(flatten)]
    pub run: RunArgs,
    #[command(subcommand)]
    pub sub: Option<Sub>,
}

/// Options every subcommand takes.
#[derive(Debug, Clone, Default, Args)]
pub struct Global {
    #[arg(
        long,
        global = true,
        value_name = "PATH",
        help = "Use this settings file instead of config.toml (also CAFF_CONFIG)"
    )]
    pub config: Option<PathBuf>,
    /// Print only errors and warnings
    #[arg(short, long, global = true)]
    pub quiet: bool,
    #[arg(
        long,
        global = true,
        value_name = "LEVEL",
        value_parser = log_level,
        help = "Logging: off, error, warn (default), info, debug, trace (also RUST_LOG)"
    )]
    pub log_level: Option<LevelFilter>,
    #[arg(
        long,
        global = true,
        value_name = "DIR",
        help = "Use the development instance in DIR (also CAFF_INSTANCE_DIR)"
    )]
    pub instance_dir: Option<PathBuf>,
}

/// What to keep awake and for how long: the options of a run, `start` and the detached session.
#[derive(Debug, Clone, Default, Args)]
#[expect(clippy::struct_excessive_bools, reason = "one per independent switch")]
pub struct RunOpts {
    /// Prevent idle sleep (the default)
    #[arg(short, long, help_heading = "Keep awake")]
    pub idle: bool,
    /// Keep the display on
    #[arg(short, long, help_heading = "Keep awake")]
    pub display: bool,
    /// Keep disks from idling
    #[arg(short = 'm', long, help_heading = "Keep awake")]
    pub disk: bool,
    /// Prevent system sleep while on AC power
    #[arg(short, long, help_heading = "Keep awake")]
    pub system: bool,
    /// Act as if the user is active (keeps the display on and unlocked)
    #[arg(short, long = "user-active", help_heading = "Keep awake")]
    pub user: bool,
    /// Lid-Closed Mode: keep running with the lid closed (needs the helper)
    #[arg(
        short = 'e',
        long = "lid-closed",
        alias = "entirely",
        help_heading = "Keep awake"
    )]
    pub lid_closed: bool,
    /// On battery, stop at PCT percent or below (off: never)
    #[arg(
        long,
        value_name = "PCT|off",
        value_parser = floor,
        requires = "lid_closed",
        help_heading = "Lid-Closed Mode limits (this run only)"
    )]
    pub battery_floor: Option<Floor>,
    /// Keep Lid-Closed Mode on when the Mac gets too hot
    #[arg(
        long,
        requires = "lid_closed",
        help_heading = "Lid-Closed Mode limits (this run only)"
    )]
    pub no_thermal_limit: bool,
    /// Resume by itself once a limit clears (the default)
    #[arg(
        long,
        requires = "lid_closed",
        conflicts_with = "no_resume",
        help_heading = "Lid-Closed Mode limits (this run only)"
    )]
    pub resume: bool,
    /// Stay stopped after a limit until started again
    #[arg(
        long,
        requires = "lid_closed",
        help_heading = "Lid-Closed Mode limits (this run only)"
    )]
    pub no_resume: bool,
    /// Same as giving WHEN; takes one value, so quote one with spaces
    #[arg(short, long, value_name = "WHEN", help_heading = "Until")]
    pub timeout: Option<String>,
    /// Stop when process PID exits
    #[arg(short, long, value_name = "PID", value_parser = pid, help_heading = "Until")]
    pub wait: Option<i32>,
}

/// The default action: keep awake, for a while or while a command runs.
#[derive(Debug, Clone, Default, Args)]
pub struct RunArgs {
    #[command(flatten)]
    pub opts: RunOpts,
    /// Run the command words as one /bin/sh -c script, joined by spaces
    #[arg(short = 'c', long, requires = "command")]
    pub shell: bool,
    /// How long to keep awake (see below)
    #[arg(value_name = "WHEN")]
    pub when: Vec<String>,
    /// The command to keep the Mac awake for, and its arguments
    #[arg(last = true, value_name = "COMMAND", allow_hyphen_values = true)]
    pub command: Vec<OsString>,
}

/// The subcommands, recognised only as the first word (after `--config`/`-q`).
#[derive(Debug, Clone, Subcommand)]
pub enum Sub {
    /// Show what keeps this Mac awake
    Status(StatusArgs),
    /// Keep the Mac awake in the background, detached from this terminal
    #[command(after_help = "Stop it with caff stop; caff list shows what runs.")]
    Start(StartArgs),
    /// Stop background sessions
    Stop(StopArgs),
    /// List background sessions
    List(ListArgs),
    /// Show and change config.toml
    Config {
        #[command(subcommand)]
        action: ConfigAction,
    },
    /// Install or remove the Lid-Closed Mode helper (asks for an administrator password)
    Helper {
        #[command(subcommand)]
        action: HelperAction,
    },
    /// Start, stop or restart the menu bar app, or start it at login
    MenuBar {
        #[command(subcommand)]
        action: MenuBarAction,
    },
}

/// `caff status`.
#[derive(Debug, Clone, Default, Args)]
pub struct StatusArgs {
    /// More detail: assertion age and on-behalf-of process
    #[arg(short, long)]
    pub verbose: bool,
    /// The JSON document (one per line with --watch)
    #[arg(short, long)]
    pub json: bool,
    /// Keep running and redraw on every change
    #[arg(short, long)]
    pub watch: bool,
}

/// `caff start`.
#[derive(Debug, Clone, Default, Args)]
pub struct StartArgs {
    #[command(flatten)]
    pub opts: RunOpts,
    /// How long to keep awake (until stopped if left out)
    #[arg(value_name = "WHEN")]
    pub when: Vec<String>,
}

/// `caff stop`.
#[derive(Debug, Clone, Default, Args)]
pub struct StopArgs {
    /// The session to stop (caff list); left out, the only one running
    #[arg(value_name = "ID", conflicts_with = "all")]
    pub id: Option<u32>,
    /// Stop every session
    #[arg(short, long)]
    pub all: bool,
}

/// `caff list`.
#[derive(Debug, Clone, Default, Args)]
pub struct ListArgs {
    /// One JSON array
    #[arg(short, long)]
    pub json: bool,
}

/// `caff config`.
#[derive(Debug, Clone, Subcommand)]
pub enum ConfigAction {
    /// Print the settings file's path
    Path,
    /// Print every setting with its value, marking defaults
    Show,
    /// Write the commented template if no settings file exists
    Init,
    #[command(about = "Print one setting's value (e.g. lid_closed.battery_floor)")]
    Get {
        /// The dotted key
        key: String,
    },
    /// Change one setting, keeping the file's comments
    Set {
        /// The dotted key
        key: String,
        /// The new value (true, false, 20, off, …)
        value: String,
    },
    #[command(about = "Open the settings file in $VISUAL, $EDITOR or TextEdit")]
    Edit,
    /// Check the settings file; exits 1 if anything is wrong
    Validate,
}

/// `caff helper`.
#[derive(Debug, Clone, Copy, Subcommand)]
pub enum HelperAction {
    /// Install or update the helper
    Install,
    /// Remove the helper
    Uninstall,
}

/// `caff menu-bar`.
#[derive(Debug, Clone, Copy, Subcommand)]
pub enum MenuBarAction {
    /// Start the menu bar app
    Start,
    /// Quit the menu bar app
    Stop,
    /// Quit the menu bar app and start it again
    Restart,
    /// Say whether it runs and whether it starts at login
    Status,
    /// Start it at login, and now
    Enable,
    /// Do not start it at login (quitting one that launchd started)
    Disable,
}

/// The first words that name a subcommand.
pub const SUBCOMMANDS: [&str; 7] = [
    "status", "start", "stop", "list", "config", "helper", "menu-bar",
];

/// The first word of the detached process `caff start` runs: `start`'s options follow. Once the
/// session holds, it writes its id on stdout and points 0-2 at `/dev/null`. Not a clap
/// subcommand, so neither help, completions nor the man page offer it.
pub const SESSION: &str = "__session";

fn floor(text: &str) -> Result<Floor, String> {
    if text.eq_ignore_ascii_case("off") {
        return Ok(Floor::Off);
    }
    match text.trim_end_matches('%').parse::<u8>() {
        Ok(p @ 1..=100) => Ok(Floor::Percent(p)),
        _ => Err("expected a whole number from 1 to 100, or off".to_owned()),
    }
}

fn log_level(text: &str) -> Result<LevelFilter, String> {
    crate::level(text).ok_or_else(|| "expected off, error, warn, info, debug or trace".to_owned())
}

fn pid(text: &str) -> Result<i32, String> {
    text.bytes()
        .all(|b| b.is_ascii_digit())
        .then(|| text.parse::<i32>().ok())
        .flatten()
        .filter(|&p| p > 0)
        .ok_or_else(|| "not a process ID".to_owned())
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    use super::{Cli, SUBCOMMANDS};

    #[test]
    fn the_definition_is_consistent() {
        Cli::command().debug_assert();
    }

    #[test]
    fn subcommand_words_match_the_definition() {
        let cmd = Cli::command();
        let mut names: Vec<&str> = cmd.get_subcommands().map(clap::Command::get_name).collect();
        names.sort_unstable();
        let mut want = SUBCOMMANDS.to_vec();
        want.sort_unstable();
        assert_eq!(names, want);
    }
}
