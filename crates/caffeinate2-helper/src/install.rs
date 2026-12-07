//! The root side of `caffeinate2-helper install | uninstall` ([`run`]): the helper copying itself,
//! writing the PROD launchd plist (`caffeinate2_ipc::plist`), bootout and bootstrap, uninstall, and
//! the one-time removal of a 0.9 install.
//!
//! Every path comes from the PROD [`Instance`] the bin passes ([`Instance::prod`]), the 0.9 ones
//! included (they sit beside 1.0's), so nothing here names a real path and no test can reach one.
//! Nothing comes from the environment but the bin's instance choice, and the installer's children
//! get only `PATH=/usr/bin:/bin:/usr/sbin:/sbin`.

use caffeinate2_sys::paths::{Instance, InstanceKind};
use caffeinate2_sys::{log, user};

mod root;

/// `caffeinate2-helper install` or `uninstall`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verb {
    /// Install or upgrade the helper, removing a 0.9 install if there is one.
    Install,
    /// Stop and remove the helper, and a 0.9 install if there is one.
    Uninstall,
}

/// What a DEV `install` or `uninstall` prints.
const DEV_REFUSAL: &[u8] = b"a DEV instance is not installed; run this binary with no arguments\n";

/// `caffeinate2-helper install | uninstall`: 0 done, 1 failed, 64 for the DEV instance (nothing is
/// installed), 77 when not root.
#[must_use]
pub fn run(inst: &Instance, verb: Verb) -> u8 {
    if matches!(inst.kind, InstanceKind::Dev { .. }) {
        log::write_stderr(DEV_REFUSAL);
        return 64;
    }
    // I1, U1: the installer refuses unless it is root.
    if user::euid() != 0 {
        log::write_stderr(b"caffeinate2-helper: install and uninstall must run as root\n");
        return 77;
    }
    as_root(inst, verb)
}

fn as_root(inst: &Instance, verb: Verb) -> u8 {
    let Some(lay) = root::Layout::of(inst) else {
        log::write_stderr(b"caffeinate2-helper: the instance's paths are not absolute\n");
        return 1;
    };
    let mut host = root::Real;
    match verb {
        Verb::Install => {
            // I2: the helper copies itself, once the file checks out.
            let read = std::env::current_exe()
                .and_then(|exe| exe.canonicalize())
                .map_err(|e| format!("cannot find its own executable: {e}"))
                .and_then(|exe| root::read_source(&exe));
            let bytes = match read {
                Ok(b) => b,
                Err(why) => {
                    log::write_stderr(format!("caffeinate2-helper: {why}\n").as_bytes());
                    return 1;
                }
            };
            root::install(inst, &lay, &bytes, root::Owner::ROOT, &mut host)
        }
        Verb::Uninstall => root::uninstall(&lay, &mut host),
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::{Verb, run};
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

    // DEV `install` and `uninstall` exit 64 and install nothing; as a non-root user the PROD ones
    // exit 77 (I1, U1) before touching anything.
    #[test]
    fn sec5_3_dev_exits_64_and_non_root_77() {
        let dev = Instance::dev(Path::new("/nonexistent-caffeinate2-dev"));
        assert_eq!(run(&dev, Verb::Install), 64);
        assert_eq!(run(&dev, Verb::Uninstall), 64);
        if caffeinate2_sys::user::euid() == 0 {
            return; // never act on PROD-shaped paths as root
        }
        let mut inst = prod_values();
        let base = PathBuf::from("/nonexistent-caffeinate2-root");
        inst.socket = base.join("s");
        inst.record = base.join("r");
        inst.kind = InstanceKind::Prod {
            label: "test.label",
            plist: base.join("p"),
            binary: base.join("b"),
        };
        assert_eq!(run(&inst, Verb::Install), 77);
        assert_eq!(run(&inst, Verb::Uninstall), 77);
    }
}
