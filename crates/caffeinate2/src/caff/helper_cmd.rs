//! `caff helper install | uninstall`: `caffeinate2_ipc::client::install` or `uninstall` with
//! `Elevation::Terminal`, printing the helper's lines verbatim and exiting with its status.

use std::process::ExitCode;

use super::cli::HelperAction;

use caffeinate2_core::context::Context;
use caffeinate2_ipc::client::{self, Elevation, InstallError, InstallOutcome};
use caffeinate2_sys::log;

/// P2's line: the installed helper is this build.
const CURRENT: &str = "caffeinate2-helper is already installed and current.\n";

/// `caff helper`.
#[must_use]
pub fn main(action: HelperAction, ctx: &Context) -> ExitCode {
    let result = match action {
        HelperAction::Install => client::install(&ctx.instance, Elevation::Terminal),
        HelperAction::Uninstall => client::uninstall(&ctx.instance, Elevation::Terminal)
            .map(|()| InstallOutcome::Installed),
    };
    let (stdout, stderr, code) = reply(&result);
    // A closed stdout changes nothing: the install happened.
    let _ = log::write_stdout(stdout.as_bytes());
    log::write_stderr(stderr.as_bytes());
    ExitCode::from(code)
}

/// What caff prints besides the root side's own lines (`client::install` says who prints what),
/// and its exit status: the installer's (or sudo's), or 1 for a client error.
fn reply(result: &Result<InstallOutcome, InstallError>) -> (String, String, u8) {
    match result {
        Ok(InstallOutcome::Installed) => (String::new(), String::new(), 0),
        Ok(InstallOutcome::AlreadyCurrent) => (CURRENT.to_owned(), String::new(), 0),
        Err(InstallError::Failed { status, message }) => {
            let line = if message.is_empty() {
                String::new()
            } else {
                format!("{message}\n")
            };
            (
                String::new(),
                line,
                u8::try_from(*status).ok().filter(|&c| c != 0).unwrap_or(1),
            )
        }
        // Only the admin dialog is cancelled; `caff` uses the terminal.
        Err(InstallError::Cancelled) => (String::new(), "caff: cancelled\n".to_owned(), 1),
        Err(InstallError::Client(e)) => (String::new(), format!("caff: {e}\n"), 1),
    }
}

#[cfg(test)]
mod tests {
    use super::reply;
    use caffeinate2_ipc::client::{ClientError, InstallError, InstallOutcome};

    // The installer's status is 64 for DEV and sudo's when sudo fails.
    #[test]
    fn sec2_7_lines_and_status() {
        assert_eq!(
            reply(&Ok(InstallOutcome::Installed)),
            (String::new(), String::new(), 0)
        );
        assert_eq!(
            reply(&Ok(InstallOutcome::AlreadyCurrent)),
            (
                "caffeinate2-helper is already installed and current.\n".to_owned(),
                String::new(),
                0
            )
        );
        let failed = |status, message: &str| {
            reply(&Err(InstallError::Failed {
                status,
                message: message.to_owned(),
            }))
        };
        assert_eq!(failed(64, ""), (String::new(), String::new(), 64));
        assert_eq!(
            failed(
                1,
                "Run this in a terminal: sudo '/x/caffeinate2-helper' install"
            ),
            (
                String::new(),
                "Run this in a terminal: sudo '/x/caffeinate2-helper' install\n".to_owned(),
                1
            )
        );
        assert_eq!(failed(-1, ""), (String::new(), String::new(), 1));
        assert_eq!(failed(300, ""), (String::new(), String::new(), 1));
        assert_eq!(
            reply(&Err(InstallError::Client(ClientError::Io(
                "/usr/bin/sudo: No such file or directory (os error 2)".to_owned()
            )))),
            (
                String::new(),
                "caff: /usr/bin/sudo: No such file or directory (os error 2)\n".to_owned(),
                1
            )
        );
    }
}
