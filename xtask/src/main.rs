//! `cargo run -p xtask -- assets <DIR>`: writes `caff`'s shell completions and man page from its
//! clap definition, so they cannot drift from the binary, and keeps the generators out of the
//! shipped crates:
//!
//! - `<DIR>/completions/_caff` (zsh), `caff.bash`, `caff.fish`
//! - `<DIR>/man/man1/caff.1` and a `caff-<subcommand>.1` page for each subcommand (so
//!   `man -M <DIR>/man caff` reads them)

use std::fs;
use std::io;
use std::path::Path;
use std::process::ExitCode;

use clap::{Command, CommandFactory};
use clap_complete::Shell;

use caffeinate2::caff::cli::Cli;

fn assets(dir: &Path) -> io::Result<()> {
    let completions = dir.join("completions");
    fs::create_dir_all(&completions)?;
    for shell in [Shell::Zsh, Shell::Bash, Shell::Fish] {
        let mut cmd = Cli::command();
        clap_complete::generate_to(shell, &mut cmd, "caff", &completions)?;
    }
    let man = dir.join("man/man1");
    fs::create_dir_all(&man)?;
    let mut cmd = Cli::command();
    // Propagates the global options and the display names (caff-status) to the subcommands.
    cmd.build();
    let source = format!("caffeinate2 {}", cmd.get_version().unwrap_or_default());
    pages(&cmd, &source, &man)
}

/// caff(1), and caff-status(1) and the rest for each subcommand the pages list.
fn pages(cmd: &Command, source: &str, man: &Path) -> io::Result<()> {
    let name = cmd.get_display_name().unwrap_or_else(|| cmd.get_name());
    let mut page = Vec::new();
    clap_mangen::Man::new(cmd.clone())
        .title(name)
        .section("1")
        .manual("caffeinate2")
        .source(source.to_owned())
        .render(&mut page)?;
    fs::write(man.join(format!("{name}.1")), page)?;
    for sub in cmd.get_subcommands().filter(|s| !s.is_hide_set()) {
        pages(sub, source, man)?;
    }
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.as_slice() {
        [task, dir] if task == "assets" => match assets(Path::new(dir)) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("xtask: {dir}: {e}");
                ExitCode::FAILURE
            }
        },
        _ => {
            eprintln!("usage: cargo run -p xtask -- assets <DIR>");
            ExitCode::from(2)
        }
    }
}
