//! The full CLI `caff`: the clap definition and parsing, the run mode with its event loop,
//! Lid-Closed Mode, detached sessions, and one file per subcommand. [`main`] is the whole
//! program after `src/bin/caff.rs`'s process set-up.

pub mod cli;
pub mod config_cmd;
pub mod helper_cmd;
pub mod lid_closed;
pub mod menu_bar_cmd;
pub mod messages;
pub mod parse;
pub mod run;
pub mod session_cmd;
pub mod status_cmd;

use std::ffi::{OsString, c_int};
use std::process::ExitCode;

use caffeinate2_core::context::Context;
use caffeinate2_sys::paths::{self, Selection};
use caffeinate2_sys::{log, user};

use cli::Global;
use parse::{Action, Parsed};

/// The context of the run-time selection, with `--config` applied: `$HOME` is never read. `Err`
/// is the line to print.
fn context(global: &Global) -> Result<Context, String> {
    let home = user::home_dir().ok_or_else(|| messages::NO_HOME.to_owned())?;
    let uid = user::uid();
    let selection = Selection::with_dir(global.instance_dir.clone().map(Into::into), uid);
    if let Selection::Dev(dir) = &selection {
        paths::prepare_dev_dir(dir).map_err(|e| format!("caff: {}: {e}\n", dir.display()))?;
    }
    let mut ctx = Context::new(&selection, &home, uid);
    if let Some(path) = &global.config {
        ctx.user.config.clone_from(path);
    }
    Ok(ctx)
}

/// A subcommand's `ExitCode` as `main`'s status. `ExitCode` hides its value, so it is matched
/// against the `ExitCode::from(u8)` values the subcommands return.
fn status(code: ExitCode) -> c_int {
    (0..=255u8)
        .find(|&n| ExitCode::from(n) == code)
        .map_or(1, c_int::from)
}

/// `caff` with `argv` (argv\[0\] included): parse, then run the action. Returns the exit status;
/// a command's death by a signal is re-raised and does not return.
#[must_use]
pub fn main(line: &[OsString]) -> c_int {
    let Parsed { global, action } = match parse::parse_caff(line) {
        Ok(p) => p,
        Err(e) => {
            // Help and the version go to stdout, errors to stderr; write errors are ignored.
            let _ = e.print();
            return e.exit_code();
        }
    };
    crate::init_logging(global.log_level);
    // A run without -e needs no home: no settings file, no helper.
    if let Action::Run(plan) = &action
        && !plan.kinds.lid_closed
    {
        return run::run(plan, None);
    }
    let ctx = match context(&global) {
        Ok(ctx) => ctx,
        Err(line) => {
            log::write_stderr(line.as_bytes());
            return 1;
        }
    };
    let quiet = global.quiet;
    match action {
        Action::Run(plan) => run::run(&plan, Some(&ctx)),
        Action::Status(args) => status(status_cmd::main(
            &status_cmd::Args {
                verbose: args.verbose,
                json: args.json,
                watch: args.watch,
            },
            &ctx,
        )),
        Action::Start(_) => status(session_cmd::start(line, quiet)),
        Action::Session(plan) => session_cmd::session(&plan, &ctx),
        Action::Stop(args) => status(session_cmd::stop(&args, &ctx, quiet)),
        Action::List(args) => status(session_cmd::list(&args, &ctx)),
        Action::Config(action) => status(config_cmd::main(&action, &ctx.user.config, quiet)),
        Action::Helper(action) => status(helper_cmd::main(action, &ctx)),
        Action::MenuBar(action) => status(menu_bar_cmd::main(action, &ctx, quiet)),
    }
}
