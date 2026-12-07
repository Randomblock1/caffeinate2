//! `caff status [-v] [--json] [--watch]`: the human output and the JSON
//! document through `caffeinate2_core::status`, the snapshot-failure message and the status exit
//! codes; `--watch` in `watch`.

mod watch;

use std::io::IsTerminal as _;
use std::process::ExitCode;

use caffeinate2_core::context::Context;
use caffeinate2_core::status::human::Style;
use caffeinate2_core::status::{document, human, probe};
use caffeinate2_sys::log;

/// `caff status`'s options, parsed by the caller.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Args {
    /// `-v`: more detail per row.
    pub verbose: bool,
    /// `-j` / `--json`: the JSON document.
    pub json: bool,
    /// `-w` / `--watch`: redraw on every change until interrupted.
    pub watch: bool,
}

/// "could not read power assertions", its `IOReturn` written as a failed assertion's is:
/// `{name} 0x{hex}`.
fn snapshot_failed(code: Option<libcaff::IoReturn>) -> String {
    let detail = match code {
        Some(c) => format!("{} 0x{:08x}", c.name(), c.bits()),
        None => "no IOReturn".to_owned(),
    };
    format!("caff: could not read power assertions ({detail})\n")
}

/// `caff status`. Reads only: no assertion, no file write, one STATUS per render. With `--watch`
/// it renders again on every change and returns only on an error.
#[must_use]
pub fn main(args: &Args, ctx: &Context) -> ExitCode {
    if args.watch {
        return watch::run(*args, ctx);
    }
    let report = match document::report(&probe::read(ctx)) {
        Ok(r) => r,
        Err(code) => {
            log::write_stderr(snapshot_failed(code).as_bytes());
            return ExitCode::from(1);
        }
    };
    let text = if args.json {
        format!("{}\n", document::json(&report))
    } else {
        let style = Style::detect(
            std::io::stdout().is_terminal(),
            std::env::var_os("NO_COLOR").as_deref(),
            std::env::var_os("TERM").as_deref(),
        );
        human::render_styled(&report, args.verbose, ctx.home.as_deref(), style)
    };
    match log::write_stdout(text.as_bytes()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::from(1),
    }
}

#[cfg(test)]
mod tests {
    use super::snapshot_failed;

    // The snapshot failure, `({IOReturn})` in the `{name} 0x{hex}` form.
    #[test]
    fn c3_8_e150_bytes() {
        assert_eq!(
            snapshot_failed(Some(libcaff::IoReturn::NOT_FOUND)),
            "caff: could not read power assertions (kIOReturnNotFound 0xe00002f0)\n"
        );
        assert_eq!(
            snapshot_failed(Some(libcaff::IoReturn::new(0x1234))),
            "caff: could not read power assertions (IOReturn 0x00001234)\n"
        );
        assert_eq!(
            snapshot_failed(None),
            "caff: could not read power assertions (no IOReturn)\n"
        );
    }
}
