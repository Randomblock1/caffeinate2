//! launchd plists through the `plist` crate: the PROD helper's LaunchDaemon plist ([`plist`]),
//! which the root installer writes and the client compares with the installed file (P2), the XML
//! form every plist the code writes takes ([`xml`]), and reading a job's label and program back
//! ([`Job::parse`]) for the login item, its 0.9 migration and the root installer's 0.9 cleanup.
//! Golden bytes in `tests/golden/plists/helper.plist`.

use std::path::PathBuf;
use std::time::Duration;

use plist::{Dictionary, Value};

use caffeinate2_sys::paths::{Instance, InstanceKind};

/// launchd's minimum gap between two starts of the helper (`ThrottleInterval`). The installer's
/// check that the new helper answers waits longer than this, so a helper that crashed on its
/// first start is restarted and greeted within the check.
pub const THROTTLE_INTERVAL: Duration = Duration::from_secs(5);

/// The PROD launchd plist for `inst`, byte for byte; `None` for the DEV instance, which has no
/// launchd job. The client compares the installed file with it (P2).
#[must_use]
pub fn plist(inst: &Instance) -> Option<String> {
    let InstanceKind::Prod { label, binary, .. } = &inst.kind else {
        return None;
    };
    let mut listener = Dictionary::new();
    listener.insert(
        "SockPathName".to_owned(),
        Value::String(inst.socket.to_string_lossy().into_owned()),
    );
    listener.insert("SockPathOwner".to_owned(), Value::Integer(0.into()));
    // admin, so only administrators can connect (the kernel checks before the daemon does).
    listener.insert("SockPathGroup".to_owned(), Value::Integer(80.into()));
    listener.insert("SockPathMode".to_owned(), Value::Integer(0o660.into()));
    let mut sockets = Dictionary::new();
    sockets.insert("Listener".to_owned(), Value::Dictionary(listener));
    let mut keep_alive = Dictionary::new();
    keep_alive.insert("SuccessfulExit".to_owned(), Value::Boolean(false));
    let mut job = Dictionary::new();
    job.insert("Label".to_owned(), Value::String((*label).to_owned()));
    job.insert(
        "ProgramArguments".to_owned(),
        Value::Array(vec![Value::String(binary.to_string_lossy().into_owned())]),
    );
    job.insert("Sockets".to_owned(), Value::Dictionary(sockets));
    job.insert("RunAtLoad".to_owned(), Value::Boolean(true));
    job.insert("KeepAlive".to_owned(), Value::Dictionary(keep_alive));
    job.insert(
        "ThrottleInterval".to_owned(),
        Value::Integer(THROTTLE_INTERVAL.as_secs().into()),
    );
    job.insert(
        "ProcessType".to_owned(),
        Value::String("Interactive".to_owned()),
    );
    Some(xml(&Value::Dictionary(job)))
}

/// `value` as an XML plist, tab-indented, ending in a newline. The writer escapes every string,
/// so a path with `&`, `<` or quotes stays one string.
#[must_use]
pub fn xml(value: &Value) -> String {
    let mut out = Vec::new();
    // Writing into a Vec cannot fail, and a `Value` built in memory is always valid.
    if value.to_writer_xml(&mut out).is_err() {
        out.clear();
    }
    let mut text = String::from_utf8(out).unwrap_or_default();
    if !text.ends_with('\n') {
        text.push('\n');
    }
    text
}

/// What a launchd plist says about its job: the `Label`, and the program launchd runs (`Program`,
/// else `ProgramArguments[0]`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Job {
    /// `Label`, when it is a string.
    pub label: Option<String>,
    /// The program, when it is a non-empty string.
    pub program: Option<PathBuf>,
}

impl Job {
    /// The job in `bytes`, an XML or binary plist; `None` when it is not a plist whose root is a
    /// dictionary.
    #[must_use]
    pub fn parse(bytes: &[u8]) -> Option<Job> {
        let value = Value::from_reader(std::io::Cursor::new(bytes)).ok()?;
        let dict = value.as_dictionary()?;
        let string = |v: &Value| v.as_string().filter(|s| !s.is_empty()).map(str::to_owned);
        let program = dict.get("Program").and_then(string).or_else(|| {
            dict.get("ProgramArguments")
                .and_then(Value::as_array)
                .and_then(|a| a.first())
                .and_then(string)
        });
        Some(Job {
            label: dict
                .get("Label")
                .and_then(Value::as_string)
                .map(str::to_owned),
            program: program.map(PathBuf::from),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::{Job, THROTTLE_INTERVAL, plist};
    use crate::client::GREETING_TIMEOUT;
    use caffeinate2_sys::paths::{Instance, InstanceKind};

    /// The PROD values, typed here only to derive text; nothing acts on them.
    fn prod_values() -> Instance {
        Instance {
            socket: PathBuf::from("/var/run/caffeinate2-helper.sock"),
            record: PathBuf::from("/var/db/caffeinate2-helper.owned"),
            kind: InstanceKind::Prod {
                label: "com.randomblock1.caffeinate2.helper",
                plist: PathBuf::from(
                    "/Library/LaunchDaemons/com.randomblock1.caffeinate2.helper.plist",
                ),
                binary: PathBuf::from("/Library/PrivilegedHelperTools/caffeinate2-helper"),
            },
        }
    }

    fn golden(name: &str) -> String {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/golden/plists")
            .join(name);
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
    }

    // The PROD plist, exact bytes (tab-indented).
    #[test]
    fn sec5_1_plist_golden_bytes() {
        assert_eq!(plist(&prod_values()).unwrap(), golden("helper.plist"));
        assert_eq!(plist(&Instance::dev(Path::new("/d"))), None);
    }

    // Paths are escaped by the writer and read back whole.
    #[test]
    fn paths_are_escaped_and_read_back() {
        let mut inst = prod_values();
        let odd = PathBuf::from("/Library/a b/<&>\"'/caffeinate2-helper");
        inst.kind = InstanceKind::Prod {
            label: "com.randomblock1.caffeinate2.helper",
            plist: PathBuf::from("/p"),
            binary: odd.clone(),
        };
        let text = plist(&inst).unwrap();
        assert!(text.contains("&lt;&amp;&gt;"), "{text}");
        let job = Job::parse(text.as_bytes()).unwrap();
        assert_eq!(job.program, Some(odd));
        assert_eq!(
            job.label.as_deref(),
            Some("com.randomblock1.caffeinate2.helper")
        );
    }

    // `Program` wins over `ProgramArguments`; an empty or missing program is `None`; a file that
    // is not a dictionary plist is `None`.
    #[test]
    fn jobs() {
        let doc = |body: &str| {
            format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<plist version=\"1.0\">\n<dict>{body}</dict>\n</plist>\n"
            )
        };
        let job = |body: &str| Job::parse(doc(body).as_bytes()).unwrap();
        assert_eq!(
            job("<key>Program</key><string>/a</string><key>ProgramArguments</key><array><string>/b</string></array>").program,
            Some(PathBuf::from("/a"))
        );
        assert_eq!(
            job("<key>ProgramArguments</key><array><string>/a&#32;b/&#x63;</string></array>")
                .program,
            Some(PathBuf::from("/a b/c"))
        );
        for body in [
            "<key>Label</key><string>x</string>",
            "<key>ProgramArguments</key><array></array>",
            "<key>ProgramArguments</key><array><string></string></array>",
            "<key>ProgramArguments</key><string>/a</string>",
        ] {
            assert_eq!(job(body).program, None, "{body}");
        }
        assert_eq!(Job::parse(b"not a plist"), None);
        assert_eq!(Job::parse(b"<plist version=\"1.0\"><array/></plist>"), None);
        assert_eq!(Job::parse(b""), None);
    }

    // The client's greeting wait and the installer's outlast one restart throttle.
    #[test]
    fn the_greeting_outlasts_the_throttle() {
        assert!(GREETING_TIMEOUT > THROTTLE_INTERVAL);
    }
}
