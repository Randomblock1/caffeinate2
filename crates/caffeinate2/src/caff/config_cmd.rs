//! `caff config path | show | init | get | set | edit | validate` over
//! `caffeinate2_core::settings`, on the file `--config`, `CAFF_CONFIG` or the instance names.

use std::ffi::OsStr;
use std::fmt::Write as _;
use std::path::Path;
use std::process::ExitCode;

use super::cli::ConfigAction;
use caffeinate2_core::settings::{self, Config, ConfigRead, Syntax};
use caffeinate2_sys::{log, spawn};

/// `caff config`.
#[must_use]
pub fn main(action: &ConfigAction, path: &Path, quiet: bool) -> ExitCode {
    let shown = path.display();
    match action {
        ConfigAction::Path => out(&format!("{shown}\n")),
        ConfigAction::Show => match settings::read(path) {
            Ok(read) => {
                err(&problems(&shown.to_string(), &read));
                out(&show(&shown.to_string(), path.exists(), &read))
            }
            Err(syntax) => fail(&format!("caff: {shown}: {}\n", syntax_text(&syntax))),
        },
        ConfigAction::Init => match settings::init(path) {
            Ok(true) if quiet => ExitCode::SUCCESS,
            Ok(true) => out(&format!("Wrote {shown}\n")),
            Ok(false) => fail(&format!("caff: {shown} already exists\n")),
            Err(e) => fail(&format!("caff: {shown}: {e}\n")),
        },
        ConfigAction::Get { key } => match settings::read(path) {
            Ok(read) => match settings::value_of(&read.config, key) {
                Some(value) => out(&format!("{value}\n")),
                None => usage(&format!("unknown key '{key}'; the keys are {}", keys())),
            },
            Err(syntax) => fail(&format!("caff: {shown}: {}\n", syntax_text(&syntax))),
        },
        ConfigAction::Set { key, value } => match settings::set_value(path, key, value) {
            Ok(()) => ExitCode::SUCCESS,
            Err(settings::SetError::UnknownKey) => {
                usage(&format!("unknown key '{key}'; the keys are {}", keys()))
            }
            Err(e) => fail(&format!("caff: {shown}: {key}: {e}\n")),
        },
        ConfigAction::Edit => edit(path, quiet),
        ConfigAction::Validate => validate(path, quiet),
    }
}

fn keys() -> String {
    settings::KEYS.join(", ")
}

fn out(text: &str) -> ExitCode {
    match log::write_stdout(text.as_bytes()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::from(1),
    }
}

fn err(text: &str) {
    log::write_stderr(text.as_bytes());
}

fn fail(text: &str) -> ExitCode {
    err(text);
    ExitCode::from(1)
}

fn usage(text: &str) -> ExitCode {
    err(&format!("error: {text}\n"));
    ExitCode::from(2)
}

fn syntax_text(s: &Syntax) -> String {
    match s.line {
        Some(line) => format!("line {line}: {}", s.msg),
        None => s.msg.clone(),
    }
}

/// The bad values and unknown keys of a file that parsed, one `caff:` line each.
fn problems(path: &str, read: &ConfigRead) -> String {
    let mut s = String::new();
    for w in &read.warnings {
        let at = w.line.map(|l| format!("line {l}: ")).unwrap_or_default();
        let _ = writeln!(
            s,
            "caff: {path}: {at}{}: {}; using the default.",
            w.key, w.error
        );
    }
    for k in &read.unknown_keys {
        let _ = writeln!(s, "caff: {path}: unknown key {k} (kept, but not used)");
    }
    s
}

/// Every setting as `key = value`, defaults marked, after a comment naming the file.
fn show(path: &str, exists: bool, read: &ConfigRead) -> String {
    let defaults = Config::default();
    let mut s = if exists {
        format!("# {path}\n")
    } else {
        format!("# {path} does not exist: every setting is its default\n")
    };
    for key in settings::KEYS {
        let value = settings::value_of(&read.config, key).unwrap_or_default();
        let default = settings::value_of(&defaults, key).unwrap_or_default();
        let note = if value == default { "  # default" } else { "" };
        let _ = writeln!(s, "{key} = {value}{note}");
    }
    let recent: Vec<String> = read
        .config
        .recent
        .iter()
        .map(|r| format!("{r:?}"))
        .collect();
    let _ = writeln!(s, "recent = [{}]", recent.join(", "));
    for rule in &read.config.ignore {
        let _ = writeln!(s, "# App Watcher ignores {}", rule.program.as_str());
    }
    s
}

/// Exit 0 for a file without problems (or no file), 1 otherwise.
fn validate(path: &Path, quiet: bool) -> ExitCode {
    let shown = path.display().to_string();
    match settings::read(path) {
        Err(syntax) => fail(&format!("caff: {shown}: {}\n", syntax_text(&syntax))),
        Ok(read) if read.warnings.is_empty() && read.unknown_keys.is_empty() => {
            if quiet {
                return ExitCode::SUCCESS;
            }
            if path.exists() {
                out(&format!("{shown}: ok\n"))
            } else {
                out(&format!(
                    "{shown} does not exist: every setting is its default\n"
                ))
            }
        }
        Ok(read) => fail(&problems(&shown, &read)),
    }
}

/// Opens the file (written from the template first if missing) in `$VISUAL` or `$EDITOR`, run
/// through `/bin/sh` so it may carry arguments (`code -w`), and checks it after the editor
/// exits; without either, in `TextEdit` (`open -t`), which returns at once.
fn edit(path: &Path, quiet: bool) -> ExitCode {
    if let Err(e) = settings::init(path) {
        return fail(&format!("caff: {}: {e}\n", path.display()));
    }
    let editor = ["VISUAL", "EDITOR"]
        .into_iter()
        .filter_map(std::env::var_os)
        .find(|v| !v.is_empty());
    let stdio = spawn::reserve_stdio().inherited();
    // As git runs its editor: the variable is shell text, so `code -w` keeps its argument.
    let script = editor.as_ref().map(|e| {
        let mut s = e.clone();
        s.push(" \"$@\"");
        s
    });
    let argv: Vec<&OsStr> = match &script {
        Some(script) => vec![
            OsStr::new("/bin/sh"),
            OsStr::new("-c"),
            script.as_os_str(),
            OsStr::new("sh"),
            path.as_os_str(),
        ],
        None => vec![
            OsStr::new("/usr/bin/open"),
            OsStr::new("-t"),
            path.as_os_str(),
        ],
    };
    let builder = stdio
        .iter()
        .fold(spawn::SpawnBuilder::new(argv), |b, &fd| b.inherit(fd));
    let status = match builder.spawn().and_then(spawn::wait_exit) {
        Ok(status) => status,
        Err(e) => return fail(&format!("caff: cannot start the editor: {e}\n")),
    };
    if status != 0 {
        return fail(&format!("caff: the editor exited with status {status}\n"));
    }
    if editor.is_some() {
        validate(path, quiet)
    } else {
        ExitCode::SUCCESS
    }
}

#[cfg(test)]
mod tests {
    use super::{problems, show};
    use caffeinate2_core::settings;

    #[test]
    fn show_marks_defaults_and_names_the_file() {
        let read = settings::parse("[lid_closed]\nbattery_floor = 30\n").unwrap();
        let text = show("/x/config.toml", true, &read);
        assert!(text.starts_with("# /x/config.toml\n"), "{text}");
        assert!(text.contains("lid_closed.battery_floor = 30\n"), "{text}");
        assert!(
            text.contains("lid_closed.resume = true  # default\n"),
            "{text}"
        );
        let missing = show("/x/config.toml", false, &settings::ConfigRead::default());
        assert!(
            missing.starts_with("# /x/config.toml does not exist"),
            "{missing}"
        );
    }

    #[test]
    fn problems_name_the_key_and_line() {
        let read = settings::parse("[lid_closed]\nbattery_floor = 300\nbogus = 1\n").unwrap();
        let text = problems("/x/config.toml", &read);
        assert!(
            text.starts_with("caff: /x/config.toml: line 2: lid_closed.battery_floor: "),
            "{text}"
        );
        assert!(text.contains("unknown key lid_closed.bogus"), "{text}");
    }
}
