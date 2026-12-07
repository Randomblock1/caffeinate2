//! The root steps on temp directories, with a fake `Host` that records each tool run, setting
//! read and write and greeting (the list of steps for a starting state), and plays launchd,
//! the setting, Open Directory and the new daemon.

use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::daemon::short_build;

use super::{Host, Layout, Owner, Ran, Tool, install, stage, uninstall};
use caffeinate2_ipc::client::ClientError;
use caffeinate2_ipc::plist::plist;
use caffeinate2_ipc::proto::{BUILD_ID, Greeting, PROTO};
use caffeinate2_sys::paths::{Instance, InstanceKind};
use libcaff::IoReturn;

const LABEL: &str = "com.randomblock1.caffeinate2.helper";
const BYTES: &[u8] = b"the new helper's bytes";
const LAUNCHCTL: &str = "/bin/launchctl";
const JOB: &str = "system/com.randomblock1.caffeinate2.helper";
const DSCL: &str = "/usr/bin/dscl -plist . -read /Groups/caffeinate2";
const DSEDITGROUP: &str = "/usr/sbin/dseditgroup -o delete caffeinate2";
/// `dscl -plist . -read /Groups/caffeinate2` for the group 0.9.0 made (`dseditgroup -o create`).
const NO_MEMBERS: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\">\n<dict>\n\t<key>dsAttrTypeStandard:AppleMetaNodeLocation</key>\n\t<array>\n\t\t<string>/Local/Default</string>\n\t</array>\n\t<key>dsAttrTypeStandard:PrimaryGroupID</key>\n\t<array>\n\t\t<string>502</string>\n\t</array>\n\t<key>dsAttrTypeStandard:RecordName</key>\n\t<array>\n\t\t<string>caffeinate2</string>\n\t</array>\n</dict>\n</plist>\n";
/// The same group with a nested group, which an older check that read only `GroupMembership`
/// called empty.
const NESTED: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<plist version=\"1.0\">\n<dict>\n\t<key>dsAttrTypeStandard:NestedGroups</key>\n\t<array>\n\t\t<string>ABCDEFAB-CDEF-ABCD-EFAB-CDEF00000050</string>\n\t</array>\n\t<key>dsAttrTypeStandard:RecordName</key>\n\t<array>\n\t\t<string>caffeinate2</string>\n\t</array>\n</dict>\n</plist>\n";
const HINT: &str = "If caffeinate2-helper is switched off in System Settings → General → Login Items & Extensions, switch it on and run this again.";
const CLEAR_FAILED: &str = "could not re-enable sleep; run: sudo pmset -a disablesleep 0";

fn build() -> String {
    BUILD_ID.to_owned()
}

/// What `launchctl print` finds after the bootout.
#[derive(Debug, Clone, Copy)]
enum Job {
    /// Still loaded for this many more polls, then gone.
    StopsAfter(usize),
    /// Never gone.
    Stuck,
    /// `print` cannot be started at all (status -1).
    Unstartable,
}

/// The fake world: launchd, the setting, the `caffeinate2` group and the new daemon.
struct Fake {
    trace: Vec<String>,
    said: Vec<String>,
    warned: Vec<String>,
    job: Job,
    setting: bool,
    read_fails: bool,
    /// Whether a write of 0 takes effect.
    write_lands: bool,
    /// `dscl . -read` output when the group exists.
    group: Option<&'static str>,
    dseditgroup: i32,
    enable: (i32, &'static str),
    bootstrap: (i32, &'static str),
    greeting: Result<Greeting, ClientError>,
    /// What `print` finds from the greeting on: the new job.
    new_job: Option<Job>,
    clock: Duration,
}

impl Fake {
    fn new() -> Fake {
        Fake {
            trace: Vec::new(),
            said: Vec::new(),
            warned: Vec::new(),
            job: Job::StopsAfter(0),
            setting: false,
            read_fails: false,
            write_lands: true,
            group: None,
            dseditgroup: 0,
            enable: (0, ""),
            bootstrap: (0, ""),
            greeting: Ok(Greeting {
                proto: PROTO,
                version: "1.0.0".to_owned(),
                build: build(),
                instance: "prod".to_owned(),
            }),
            new_job: None,
            clock: Duration::ZERO,
        }
    }

    fn count(&self, step: &str) -> usize {
        self.trace.iter().filter(|s| *s == step).count()
    }
}

impl Host for Fake {
    fn tool(&mut self, tool: Tool, args: &[&OsStr]) -> Ran {
        let args: Vec<String> = args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        self.trace
            .push(format!("{} {}", tool.path(), args.join(" ")));
        let (status, text) = match (tool, args[0].as_str()) {
            (Tool::Launchctl, "bootout") => (3, "Boot-out failed: 3: No such process\n"),
            (Tool::Launchctl, "print") => match self.job {
                Job::Unstartable => (-1, "/bin/launchctl: Resource temporarily unavailable"),
                Job::Stuck => (0, ""),
                Job::StopsAfter(0) => (113, "Could not find service\n"),
                Job::StopsAfter(n) => {
                    self.job = Job::StopsAfter(n - 1);
                    (0, "")
                }
            },
            (Tool::Launchctl, "enable") => self.enable,
            (Tool::Launchctl, "bootstrap") => self.bootstrap,
            (Tool::Dscl, _) => self.group.map_or((56, ""), |out| (0, out)),
            (Tool::Dseditgroup, _) => (self.dseditgroup, "Group not found.\n"),
            _ => panic!("unexpected tool run {args:?}"),
        };
        Ran {
            status,
            text: text.to_owned(),
        }
    }

    fn read_setting(&mut self) -> Result<bool, IoReturn> {
        self.trace.push("read setting".to_owned());
        if self.read_fails {
            Err(IoReturn::ERROR)
        } else {
            Ok(self.setting)
        }
    }

    fn write_setting(&mut self, disabled: bool) -> Result<(), IoReturn> {
        self.trace
            .push(format!("write setting {}", u8::from(disabled)));
        if self.write_lands {
            self.setting = disabled;
        }
        Ok(())
    }

    fn greeting(&mut self, inst: &Instance) -> Result<Greeting, ClientError> {
        assert_eq!(inst.name(), "prod");
        self.trace.push("greeting".to_owned());
        if let Some(job) = self.new_job {
            self.job = job;
        }
        self.greeting.clone()
    }

    fn pause(&mut self, d: Duration) {
        self.clock += d;
    }

    fn now(&mut self) -> Duration {
        self.clock
    }

    fn say(&mut self, line: &str) {
        self.said.push(line.to_owned());
    }

    fn warn(&mut self, line: &str) {
        self.warned.push(line.to_owned());
    }
}

/// A PROD-shaped instance on a fresh temp directory: `PHT/` (absent), `LD/`, `run/`, `db/`,
/// owned by this user and mode 0755.
struct Machine {
    dir: PathBuf,
    inst: Instance,
    lay: Layout,
    owner: Owner,
}

impl Machine {
    fn new(name: &str) -> Machine {
        // Short: the 0.9 socket path must fit `sun_path`. Canonical: `/var` is a symlink, which I3
        // refuses above the directories.
        let dir = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("c2i{}{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        for sub in ["", "LD", "run", "db"] {
            fs::create_dir_all(dir.join(sub)).unwrap();
            fs::set_permissions(dir.join(sub), fs::Permissions::from_mode(0o755)).unwrap();
        }
        let inst = Instance {
            socket: dir.join("run/caffeinate2-helper.sock"),
            record: dir.join("db/caffeinate2-helper.owned"),
            kind: InstanceKind::Prod {
                label: LABEL,
                plist: dir.join(format!("LD/{LABEL}.plist")),
                binary: dir.join("PHT/caffeinate2-helper"),
            },
        };
        let lay = Layout::of(&inst).unwrap();
        let meta = fs::metadata(&dir).unwrap();
        let owner = Owner {
            uid: meta.uid(),
            gid: meta.gid(),
        };
        Machine {
            dir,
            inst,
            lay,
            owner,
        }
    }

    fn install(&self, host: &mut Fake) -> u8 {
        install(&self.inst, &self.lay, BYTES, self.owner, host)
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.dir.join(rel)
    }

    fn write(&self, rel: &str, text: &str) {
        let p = self.path(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::set_permissions(p.parent().unwrap(), fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(p, text).unwrap();
    }

    /// A socket file, as a daemon that died leaves it.
    fn socket(&self, rel: &str) {
        drop(UnixListener::bind(self.path(rel)).unwrap());
    }

    fn exists(&self, rel: &str) -> bool {
        fs::symlink_metadata(self.path(rel)).is_ok()
    }

    /// The dot-files in the tools and daemons directories: whatever staging left behind.
    fn staged(&self) -> Vec<String> {
        let mut names = Vec::new();
        for dir in [&self.lay.tools_dir, &self.lay.daemons_dir] {
            for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.starts_with('.') {
                    names.push(name);
                }
            }
        }
        names
    }

    /// The 0.9 install: its plist under the shared label, binary, socket, ledger owning the
    /// disable; the setting on and the group without members.
    fn with_09(&self, fake: &mut Fake) {
        let old = self.path(&format!("PHT/{LABEL}"));
        self.write(&format!("LD/{LABEL}.plist"), &plist_09(&old));
        self.write(&format!("PHT/{LABEL}"), "0.9 helper");
        self.socket("run/caffeinate2.sock");
        self.write("db/caffeinate2.lock", LEDGER_09);
        fake.setting = true;
        fake.group = Some(NO_MEMBERS);
    }
}

/// 0.9.0's `helper_plist_content(binary)`, as its serializer wrote it (master's
/// `src/entirely/install.rs`): `KeepAlive` true, no `Sockets`, no trailing newline.
fn plist_09(binary: &Path) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\">\n<dict>\n\t<key>Label</key>\n\t<string>{LABEL}</string>\n\t<key>ProgramArguments</key>\n\t<array>\n\t\t<string>{}</string>\n\t</array>\n\t<key>RunAtLoad</key>\n\t<true/>\n\t<key>KeepAlive</key>\n\t<true/>\n\t<key>ProcessType</key>\n\t<string>Interactive</string>\n</dict>\n</plist>",
        binary.display()
    )
}

/// A 0.9.0 ledger during a hold: the marker first, the generation, one holder.
const LEDGER_09: &str = "!disabled\n!generation:3\n4242:1733400000:123456\n";

impl Drop for Machine {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn mode(path: &Path) -> u32 {
    fs::symlink_metadata(path).unwrap().mode() & 0o7777
}

fn launchctl(args: &str) -> String {
    format!("{LAUNCHCTL} {args}")
}

/// The tool runs of an install that finds no running job and no 0.9.
fn plain_install_trace(m: &Machine) -> Vec<String> {
    vec![
        launchctl(&format!("bootout {JOB}")),
        launchctl(&format!("print {JOB}")),
        launchctl(&format!("enable {JOB}")),
        launchctl(&format!("bootstrap system {}", m.lay.plist.display())),
        "greeting".to_owned(),
    ]
}

fn installed_line() -> String {
    format!(
        "Installed caffeinate2-helper 1.0.0 (build {}).",
        short_build(BUILD_ID)
    )
}

// I3-I9 on a machine with nothing installed: the tools directory is made 0755, the binary is 0755
// and the plist 0644 with the golden bytes, both owned by root (here the test user), nothing staged
// is left, and launchd is told in the order bootout, print, enable, bootstrap.
#[test]
fn i3_to_i9_fresh_install() {
    let m = Machine::new("fresh");
    let mut fake = Fake::new();
    assert_eq!(m.install(&mut fake), 0);
    assert_eq!(fake.trace, plain_install_trace(&m));
    assert_eq!(fake.said, [installed_line()]);
    assert!(fake.warned.is_empty(), "{:?}", fake.warned);
    assert_eq!(mode(&m.lay.tools_dir), 0o755);
    assert_eq!(fs::read(&m.lay.binary).unwrap(), BYTES);
    assert_eq!(mode(&m.lay.binary), 0o755);
    assert_eq!(
        fs::read_to_string(&m.lay.plist).unwrap(),
        plist(&m.inst).unwrap()
    );
    assert_eq!(mode(&m.lay.plist), 0o644);
    for p in [&m.lay.binary, &m.lay.plist] {
        let meta = fs::metadata(p).unwrap();
        assert_eq!((meta.uid(), meta.gid()), (m.owner.uid, m.owner.gid));
    }
    assert_eq!(m.staged(), Vec::<String>::new());
}

// An upgrade is the same install; I7 replaces the binary and the plist.
#[test]
fn i7_replaces_an_installed_helper() {
    let m = Machine::new("upgrade");
    m.write("PHT/caffeinate2-helper", "old build");
    m.write(&format!("LD/{LABEL}.plist"), "old plist");
    let mut fake = Fake::new();
    fake.job = Job::StopsAfter(3);
    assert_eq!(m.install(&mut fake), 0);
    assert_eq!(fake.count(&launchctl(&format!("print {JOB}"))), 4);
    assert_eq!(fs::read(&m.lay.binary).unwrap(), BYTES);
    assert_eq!(
        fs::read_to_string(&m.lay.plist).unwrap(),
        plist(&m.inst).unwrap()
    );
    // Not 0.9's plist: no removal line.
    assert_eq!(fake.said, [installed_line()]);
}

// I3: each directory, and every one above it, must be a real directory, root-owned, not writable
// by group or others; /Library/LaunchDaemons must exist. A refusal names the directory at fault,
// touches nothing and asks launchd nothing.
#[test]
fn i3_refuses_unsafe_directories() {
    type Setup = fn(&Machine) -> (Owner, PathBuf);
    let cases: [(&str, Setup, &str); 6] = [
        (
            "link",
            |m| {
                fs::create_dir(m.path("real")).unwrap();
                symlink(m.path("real"), m.path("PHT")).unwrap();
                (m.owner, m.path("PHT"))
            },
            "is not a directory",
        ),
        (
            "gw",
            |m| {
                fs::create_dir(m.path("PHT")).unwrap();
                fs::set_permissions(m.path("PHT"), fs::Permissions::from_mode(0o775)).unwrap();
                (m.owner, m.path("PHT"))
            },
            "can be written by others than root",
        ),
        (
            "owner",
            |m| {
                fs::create_dir(m.path("PHT")).unwrap();
                fs::set_permissions(m.path("PHT"), fs::Permissions::from_mode(0o755)).unwrap();
                let other = Owner {
                    uid: m.owner.uid + 1,
                    gid: m.owner.gid,
                };
                // The first directory above that root does not own is the test user's.
                let mut above: Vec<&Path> = m.dir.ancestors().collect();
                above.reverse();
                let first = above
                    .into_iter()
                    .find(|p| fs::metadata(p).unwrap().uid() != 0)
                    .unwrap()
                    .to_owned();
                (other, first)
            },
            "is not owned by root",
        ),
        (
            "noLD",
            |m| {
                fs::remove_dir(m.path("LD")).unwrap();
                (m.owner, m.path("LD"))
            },
            "is missing",
        ),
        (
            "gwup",
            |m| {
                fs::set_permissions(&m.dir, fs::Permissions::from_mode(0o775)).unwrap();
                (m.owner, m.dir.clone())
            },
            "can be written by others than root",
        ),
        (
            "linkup",
            |m| {
                // The tools directory is reached through a symlinked directory above it.
                fs::create_dir(m.path("up")).unwrap();
                symlink(m.path("up"), m.path("lnk")).unwrap();
                (m.owner, m.path("lnk"))
            },
            "is not a directory",
        ),
    ];
    for (name, setup, why) in cases {
        let mut m = Machine::new(name);
        let (owner, at) = setup(&m);
        if name == "linkup" {
            let InstanceKind::Prod { label, plist, .. } = m.inst.kind.clone() else {
                unreachable!()
            };
            m.inst.kind = InstanceKind::Prod {
                label,
                plist,
                binary: m.path("lnk/PHT/caffeinate2-helper"),
            };
            m.lay = Layout::of(&m.inst).unwrap();
        }
        let mut fake = Fake::new();
        assert_eq!(
            install(&m.inst, &m.lay, BYTES, owner, &mut fake),
            1,
            "{name}"
        );
        assert_eq!(
            fake.warned,
            [format!("refusing to install: {} {why}", at.display())],
            "{name}"
        );
        assert!(fake.trace.is_empty(), "{name}: {:?}", fake.trace);
        assert!(!m.lay.binary.exists(), "{name}");
    }
}

// I3: a tools directory the install makes is exactly 0755 and root's, though it is made 0700
// first, so no umask can leave it closed to the client that looks for the installed binary.
#[test]
fn i3_a_made_tools_directory_is_0755() {
    let m = Machine::new("made");
    assert!(!m.exists("PHT"));
    assert_eq!(m.install(&mut Fake::new()), 0);
    assert_eq!(mode(&m.lay.tools_dir), 0o755);
}

// I4: staging never follows or reuses a file planted at a staged name: each run's names are new;
// leftovers of a crashed run (`.<name>.<pid>.<n>.tmp`, the older `.<name>.new`, a symlink among
// them) are swept without following them, and nothing else with a dot is.
#[test]
fn i4_staging_uses_new_names_and_sweeps_leftovers() {
    let m = Machine::new("stage");
    fs::create_dir(m.path("PHT")).unwrap();
    fs::set_permissions(m.path("PHT"), fs::Permissions::from_mode(0o755)).unwrap();
    let target = m.path("target");
    fs::write(&target, "do not touch").unwrap();
    let crashed = [
        "PHT/.caffeinate2-helper.123.0.tmp",
        "PHT/.caffeinate2-helper.new",
        &format!("LD/.{LABEL}.plist.9.4.tmp"),
    ];
    for rel in crashed {
        fs::write(m.path(rel), "stale").unwrap();
    }
    symlink(&target, m.path("PHT/.caffeinate2-helper.77.1.tmp")).unwrap();
    for keep in [
        "PHT/.caffeinate2-helper.x.1.tmp",
        "PHT/.other.1.2.tmp",
        "PHT/.caffeinate2-helper.1.tmp",
    ] {
        fs::write(m.path(keep), "not ours").unwrap();
    }
    assert_eq!(m.install(&mut Fake::new()), 0);
    assert_eq!(fs::read_to_string(&target).unwrap(), "do not touch");
    let mut left = m.staged();
    left.sort();
    assert_eq!(
        left,
        [
            ".caffeinate2-helper.1.tmp",
            ".caffeinate2-helper.x.1.tmp",
            ".other.1.2.tmp"
        ]
    );
    assert_eq!(fs::read(&m.lay.binary).unwrap(), BYTES);

    // A staged file is new, owned, exactly its mode (never setuid), synced.
    let a = stage(&m.lay.binary, b"again", 0o4755, m.owner).unwrap();
    let b = stage(&m.lay.binary, b"again", 0o755, m.owner).unwrap();
    assert_ne!(a, b);
    assert_eq!(fs::read(&a).unwrap(), b"again");
    assert_eq!(mode(&a), 0o755);
    let meta = fs::metadata(&a).unwrap();
    assert_eq!((meta.uid(), meta.gid()), (m.owner.uid, m.owner.gid));
}

// I4: a staged file is removed on every path that does not commit it: a commit that fails part
// way (the plist's target is a directory) leaves the binary committed and no staged plist.
#[test]
fn i4_a_failed_commit_leaves_nothing_staged() {
    let m = Machine::new("commit");
    fs::create_dir(&m.lay.plist).unwrap();
    fs::write(m.lay.plist.join("x"), "").unwrap();
    let mut fake = Fake::new();
    assert_eq!(m.install(&mut fake), 1);
    assert!(
        fake.warned[0].starts_with(&format!("cannot install {}: ", m.lay.plist.display())),
        "{:?}",
        fake.warned
    );
    assert_eq!(m.staged(), Vec::<String>::new());
    assert!(fake.trace.iter().all(|s| !s.contains("bootstrap")));
}

// I2: the source must be a regular file, not reached through a symlink, not a FIFO (which would
// block the open), at most 64 MiB, and Mach-O (thin 64-bit or universal).
#[test]
fn i2_the_source_is_checked() {
    use super::read_source;
    let m = Machine::new("src");
    let thin = m.path("thin");
    let mut bytes = vec![0xcf, 0xfa, 0xed, 0xfe];
    bytes.extend_from_slice(b"rest of the image");
    fs::write(&thin, &bytes).unwrap();
    assert_eq!(read_source(&thin).unwrap(), bytes);
    for magic in [[0xca, 0xfe, 0xba, 0xbe], [0xca, 0xfe, 0xba, 0xbf]] {
        fs::write(m.path("fat"), magic).unwrap();
        assert_eq!(read_source(&m.path("fat")).unwrap(), magic);
    }

    let refused = |p: &Path, why: &str| {
        let e = read_source(p).unwrap_err();
        assert!(
            e.starts_with(&format!("refusing to install from {}: ", p.display()))
                && e.contains(why),
            "{e}"
        );
    };
    fs::write(m.path("script"), "#!/bin/sh\n").unwrap();
    refused(&m.path("script"), "not a Mach-O executable");
    fs::write(m.path("empty"), "").unwrap();
    refused(&m.path("empty"), "not a Mach-O executable");
    symlink(&thin, m.path("link")).unwrap();
    refused(&m.path("link"), "without following links");
    refused(&m.dir, "not a regular file");
    let fifo = m.path("fifo");
    let c = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
    assert_eq!(mkfifo(&c), 0);
    refused(&fifo, "not a regular file");
    // Sparse: 64 MiB and one byte cost no disk.
    let big = fs::File::create(m.path("big")).unwrap();
    std::io::Write::write_all(&mut &big, &[0xcf, 0xfa, 0xed, 0xfe]).unwrap();
    big.set_len(64 * 1024 * 1024 + 1).unwrap();
    refused(&m.path("big"), "over 67108864 bytes");
    refused(&m.path("missing"), "without following links");
}

/// mkfifo(2) without unsafe code here: through `/usr/bin/mkfifo`.
fn mkfifo(path: &std::ffi::CStr) -> i32 {
    let status = std::process::Command::new("/usr/bin/mkfifo")
        .arg(std::ffi::OsStr::from_bytes(path.to_bytes()))
        .status()
        .unwrap();
    if status.success() { 0 } else { -1 }
}

// I5: a job still loaded after 10 s of polls every 100 ms: the staged files are deleted, the
// message names the bootout command, exit 1, and nothing is committed or bootstrapped.
#[test]
fn i5_an_old_helper_that_does_not_stop() {
    let m = Machine::new("nostop");
    m.write(&format!("LD/{LABEL}.plist"), "old plist");
    let mut fake = Fake::new();
    fake.job = Job::Stuck;
    assert_eq!(m.install(&mut fake), 1);
    assert_eq!(
        fake.warned,
        [
            "the old helper did not stop; run: sudo launchctl bootout system/com.randomblock1.caffeinate2.helper"
        ]
    );
    assert_eq!(fake.count(&launchctl(&format!("print {JOB}"))), 101);
    assert_eq!(fake.clock, Duration::from_secs(10));
    assert!(
        fake.trace
            .iter()
            .all(|s| !s.contains("bootstrap") && !s.contains("enable"))
    );
    assert_eq!(m.staged(), Vec::<String>::new());
    assert!(!m.lay.binary.exists());
    assert_eq!(fs::read_to_string(&m.lay.plist).unwrap(), "old plist");
}

// I5: only a `print` that ran and failed says the job is gone; one that could not be started proves
// nothing, so the install waits out the 10 s and stops as above.
#[test]
fn i5_a_print_that_cannot_start_is_not_gone() {
    let m = Machine::new("noprint");
    let mut fake = Fake::new();
    fake.job = Job::Unstartable;
    assert_eq!(m.install(&mut fake), 1);
    assert_eq!(
        fake.warned,
        [
            "the old helper did not stop; run: sudo launchctl bootout system/com.randomblock1.caffeinate2.helper"
        ]
    );
    assert_eq!(fake.count(&launchctl(&format!("print {JOB}"))), 101);
    assert!(!m.lay.binary.exists() && !m.lay.plist.exists());
}

// I8: a failed enable or bootstrap prints launchctl's stderr, then the Login Items hint, and exits
// 1.
#[test]
fn i8_launchctl_failures_print_its_stderr_and_the_hint() {
    for enable in [true, false] {
        let m = Machine::new(if enable { "en" } else { "boot" });
        let mut fake = Fake::new();
        let failure = (5, "Bootstrap failed: 5: Input/output error\n");
        if enable {
            fake.enable = failure;
        } else {
            fake.bootstrap = failure;
        }
        assert_eq!(m.install(&mut fake), 1);
        assert_eq!(
            fake.warned,
            ["Bootstrap failed: 5: Input/output error", HINT]
        );
        assert_eq!(fake.count("greeting"), 0);
        assert_eq!(
            fake.count(&launchctl(&format!(
                "bootstrap system {}",
                m.lay.plist.display()
            ))),
            usize::from(!enable)
        );
    }
}

// I9: no greeting within 5 s, or another build, is exit 1 with a message.
#[test]
fn i9_the_new_helper_must_greet_with_this_build() {
    let m = Machine::new("i9");
    let mut fake = Fake::new();
    fake.greeting = Err(ClientError::Timeout);
    assert_eq!(m.install(&mut fake), 1);
    assert_eq!(
        fake.warned,
        ["the new helper did not answer (no answer within 10 s)"]
    );
    assert_eq!(fake.said, ["No caffeinate2 helper is running now."]);

    let m = Machine::new("i9b");
    let mut fake = Fake::new();
    if let Ok(g) = &mut fake.greeting {
        g.build = "0".repeat(64);
    }
    assert_eq!(m.install(&mut fake), 1);
    assert_eq!(
        fake.warned,
        [format!(
            "the new helper reports build 000000000000, not {}",
            short_build(BUILD_ID)
        )]
    );
}

// A failure after I5 (here I6's oversized ledger) with an installed 1.0 helper stopped and the
// record it could not clear on disk: U3 clears the setting with read-back and unlinks the record,
// then the old job, whose plist and binary are still in place, is bootstrapped again. The
// failure is the last line said.
#[test]
fn roll_back_before_i7_clears_and_restarts_the_old_job() {
    let m = installed("rbold");
    m.write("db/caffeinate2-helper.owned", "set -\n");
    m.write("db/caffeinate2.lock", &" ".repeat(128 * 1024 + 1));
    let mut fake = Fake::new();
    fake.setting = true;
    assert_eq!(m.install(&mut fake), 1);
    assert_eq!(
        fake.trace,
        [
            launchctl(&format!("bootout {JOB}")),
            launchctl(&format!("print {JOB}")),
            "read setting".to_owned(),
            "write setting 0".to_owned(),
            "read setting".to_owned(),
            launchctl(&format!("bootstrap system {}", m.lay.plist.display())),
        ]
    );
    assert!(!fake.setting);
    assert!(!m.exists("db/caffeinate2-helper.owned"));
    assert_eq!(
        fake.said,
        ["Restarted the helper that was installed before."]
    );
    assert_eq!(fake.warned.len(), 1);
    assert!(fake.warned[0].contains("over 128 KiB"), "{:?}", fake.warned);
    assert_eq!(fs::read_to_string(&m.lay.binary).unwrap(), "helper");
    assert_eq!(m.staged(), Vec::<String>::new());

    // The restart can fail too; that is said, and the failure stays the last line.
    let m = installed("rbold2");
    m.write("db/caffeinate2.lock", &" ".repeat(128 * 1024 + 1));
    let mut fake = Fake::new();
    fake.bootstrap = (5, "Bootstrap failed: 5: Input/output error\n");
    assert_eq!(m.install(&mut fake), 1);
    assert_eq!(
        fake.said,
        [
            "Could not restart the helper that was installed before: Bootstrap failed: 5: \
          Input/output error"
        ]
    );
    assert!(fake.warned.last().unwrap().contains("over 128 KiB"));

    // Without an old job's files nothing is bootstrapped.
    let m = Machine::new("rbnone");
    m.write("db/caffeinate2.lock", &" ".repeat(128 * 1024 + 1));
    let mut fake = Fake::new();
    assert_eq!(m.install(&mut fake), 1);
    assert!(fake.trace.iter().all(|s| !s.contains("bootstrap")));
    assert_eq!(fake.said, Vec::<String>::new());
}

// A failure at I8 or I9, with the new files committed: a job I8 may have loaded is stopped (it
// would own the record), U3 clears, and nothing is bootstrapped again: the old job's files are
// gone and the new one did not prove itself. The failure is still the last line.
#[test]
fn roll_back_after_i7_stops_the_new_job_and_clears() {
    for (name, enable) in [("rben", true), ("rbboot", false)] {
        let m = installed(name);
        let mut fake = Fake::new();
        fake.setting = true;
        let failure = (5, "Bootstrap failed: 5: Input/output error\n");
        if enable {
            fake.enable = failure;
        } else {
            fake.bootstrap = failure;
        }
        assert_eq!(m.install(&mut fake), 1);
        assert_eq!(
            fake.warned,
            ["Bootstrap failed: 5: Input/output error", HINT]
        );
        assert!(!fake.setting);
        assert!(!m.exists("db/caffeinate2-helper.owned"));
        assert_eq!(fake.said, ["No caffeinate2 helper is running now."]);
        // A failed bootstrap may still have loaded the job: it is stopped again before U3.
        assert_eq!(
            fake.count(&launchctl(&format!("bootout {JOB}"))),
            if enable { 1 } else { 2 }
        );
        assert_eq!(
            fake.count(&launchctl(&format!(
                "bootstrap system {}",
                m.lay.plist.display()
            ))),
            usize::from(!enable)
        );
    }

    let m = installed("rbi9");
    let mut fake = Fake::new();
    fake.setting = true;
    fake.greeting = Err(ClientError::Timeout);
    assert_eq!(m.install(&mut fake), 1);
    let bootstrap = launchctl(&format!("bootstrap system {}", m.lay.plist.display()));
    let at = |step: &str| fake.trace.iter().rposition(|s| s == step).unwrap();
    assert!(at("greeting") < at(&launchctl(&format!("bootout {JOB}"))));
    assert!(at(&launchctl(&format!("bootout {JOB}"))) < at("write setting 0"));
    assert_eq!(fake.count(&bootstrap), 1);
    assert!(!fake.setting);
    assert_eq!(
        fake.warned,
        ["the new helper did not answer (no answer within 10 s)"]
    );
}

// The roll-back's U3 follows the record: a clear that fails keeps the record and is the last
// line (the one the admin dialog shows); a `cleared` record leaves the setting alone; and a new
// job that does not stop is left as it is, with the bootout command said last.
#[test]
fn roll_back_u3_failures_are_said_last() {
    let m = installed("rbfail");
    let mut fake = Fake::new();
    fake.setting = true;
    fake.write_lands = false;
    fake.enable = (5, "");
    assert_eq!(m.install(&mut fake), 1);
    assert_eq!(fake.warned, [HINT, CLEAR_FAILED]);
    assert!(fake.setting);
    assert!(m.exists("db/caffeinate2-helper.owned"));

    let m = installed("rbclr");
    m.write("db/caffeinate2-helper.owned", "cleared -\n");
    let mut fake = Fake::new();
    fake.setting = true;
    fake.enable = (5, "");
    assert_eq!(m.install(&mut fake), 1);
    assert_eq!(fake.count("write setting 0"), 0);
    assert!(fake.setting);
    assert!(!m.exists("db/caffeinate2-helper.owned"));

    let m = installed("rbstuck");
    let mut fake = Fake::new();
    fake.setting = true;
    fake.greeting = Err(ClientError::Timeout);
    // The first stop finds the old job gone at once; the new one never goes.
    fake.job = Job::StopsAfter(0);
    fake.new_job = Some(Job::Stuck);
    assert_eq!(m.install(&mut fake), 1);
    assert_eq!(
        fake.warned,
        [
            "the new helper did not answer (no answer within 10 s)",
            "the new helper did not stop; run: sudo launchctl bootout \
             system/com.randomblock1.caffeinate2.helper"
        ]
    );
    assert_eq!(fake.count("write setting 0"), 0);
    assert!(m.exists("db/caffeinate2-helper.owned"));
}

// Steps a-d, the case the root end-to-end test's synthetic 0.9 layout covers: a whole 0.9 install
// is removed (its plist is replaced at I7), the disable it owned is cleared with read-back, and one
// line lists what went.
#[test]
fn sec7_5_a_to_d_a_whole_09_install() {
    let m = Machine::new("full");
    let mut fake = Fake::new();
    m.with_09(&mut fake);
    assert_eq!(m.install(&mut fake), 0);
    assert_eq!(
        fake.said,
        [
            "Removed caffeinate2 0.9 helper (label, binary, socket, ledger, group caffeinate2)."
                .to_owned(),
            "Ended 1 caffeinate2 0.9 hold(s); sleep is back on.".to_owned(),
            installed_line()
        ]
    );
    assert!(!fake.setting);
    // The whole order: the KeepAlive 0.9 daemon is stopped (I5) before its disable is cleared
    // (I6), or it could set it again; launchd is told about 1.0 only after.
    assert_eq!(
        fake.trace,
        [
            launchctl(&format!("bootout {JOB}")),
            launchctl(&format!("print {JOB}")),
            "read setting".to_owned(),
            "write setting 0".to_owned(),
            "read setting".to_owned(),
            DSCL.to_owned(),
            DSEDITGROUP.to_owned(),
            launchctl(&format!("enable {JOB}")),
            launchctl(&format!("bootstrap system {}", m.lay.plist.display())),
            "greeting".to_owned(),
        ]
    );
    for gone in [
        "db/caffeinate2.lock",
        &format!("PHT/{LABEL}"),
        "run/caffeinate2.sock",
    ] {
        assert!(!m.exists(gone), "{gone} is left");
    }
    assert_eq!(
        fs::read_to_string(&m.lay.plist).unwrap(),
        plist(&m.inst).unwrap()
    );

    // Idempotent: a second run finds nothing of 0.9.
    let mut again = Fake::new();
    again.group = Some(NO_MEMBERS);
    assert_eq!(m.install(&mut again), 0);
    assert_eq!(again.said, [installed_line()]);
    assert!(!again.trace.iter().any(|s| s == DSCL || s == "read setting"));
}

// Step a: only a `!disabled` line (trimmed, as 0.9.0 read it) means 0.9 owns the disable;
// otherwise, or with the setting already off, the setting is left alone: a 1 without the marker is
// the user's own `pmset disablesleep 1`. The ledger goes either way.
#[test]
fn sec7_5_a_the_ledger_decides_whether_to_clear() {
    for (name, ledger, setting, writes) in [
        ("owns", "!disabled\n", true, 1),
        ("nolf", "!disabled", true, 1),
        ("pad", " !disabled \n", true, 1),
        ("near", "disabled\n!disabled!\n# !disabled\n", true, 0),
        ("released", "!generation:9\n", true, 0),
        ("holder", "4242:1733400000:1\n", true, 0),
        ("off", "!disabled\n", false, 0),
        ("empty", "", true, 0),
    ] {
        let m = Machine::new(name);
        m.write("db/caffeinate2.lock", ledger);
        let mut fake = Fake::new();
        fake.setting = setting;
        assert_eq!(m.install(&mut fake), 0, "{name}");
        assert_eq!(fake.count("write setting 0"), writes, "{name}");
        assert_eq!(fake.setting, setting && writes == 0, "{name}");
        assert!(!m.exists("db/caffeinate2.lock"), "{name}");
        assert_eq!(
            fake.said[0], "Removed caffeinate2 0.9 helper (ledger).",
            "{name}"
        );
    }
}

// The 0.9 daemon is stopped before its disable is touched: with a job that takes several polls to
// go, no setting read or write, and no 0.9 file removal, comes before the poll that finds it gone.
#[test]
fn sec7_5_the_09_job_is_gone_before_anything_is_touched() {
    for uninstalling in [false, true] {
        let m = Machine::new(if uninstalling { "slowu" } else { "slow" });
        let mut fake = Fake::new();
        m.with_09(&mut fake);
        fake.job = Job::StopsAfter(4);
        let code = if uninstalling {
            uninstall(&m.lay, &mut fake)
        } else {
            m.install(&mut fake)
        };
        assert_eq!(code, 0);
        let gone = fake
            .trace
            .iter()
            .rposition(|s| s.starts_with(&launchctl("print")))
            .unwrap();
        let first_setting = fake
            .trace
            .iter()
            .position(|s| s.contains("setting"))
            .unwrap();
        assert!(gone < first_setting, "{:?}", fake.trace);
        assert_eq!(fake.count(&launchctl(&format!("print {JOB}"))), 5);
        assert!(!fake.setting);
    }
}

// Step a: a ledger over 128 KiB (0.9.0 never wrote one) cannot be read whole, so whether it holds
// `!disabled` is unknown: the run stops with exit 1 and the file and the setting stay.
#[test]
fn sec7_5_a_an_oversized_ledger_stops_the_run() {
    let m = Machine::new("bigl");
    m.write("db/caffeinate2.lock", &" ".repeat(128 * 1024 + 1));
    let mut fake = Fake::new();
    fake.setting = true;
    assert_eq!(m.install(&mut fake), 1);
    assert_eq!(fake.warned.len(), 1);
    assert!(fake.warned[0].contains("over 128 KiB"), "{:?}", fake.warned);
    assert!(m.exists("db/caffeinate2.lock"));
    assert!(fake.setting);
    assert_eq!(fake.count("write setting 0"), 0);
    assert!(!m.lay.binary.exists());
    assert_eq!(m.staged(), Vec::<String>::new());
}

// Step a: a clear that does not take (or an unreadable setting that never reads back 0) aborts with
// exit 1 and the pmset line; the ledger stays and nothing is committed.
#[test]
fn sec7_5_a_a_failed_clear_aborts() {
    for read_fails in [false, true] {
        let m = Machine::new(if read_fails { "unread" } else { "stuck" });
        m.write("db/caffeinate2.lock", "!disabled\n");
        let mut fake = Fake::new();
        fake.setting = true;
        fake.write_lands = false;
        fake.read_fails = read_fails;
        assert_eq!(m.install(&mut fake), 1);
        assert_eq!(fake.warned, [CLEAR_FAILED]);
        assert_eq!(fake.count("read setting"), 11);
        assert!(m.exists("db/caffeinate2.lock"));
        assert!(!m.lay.binary.exists());
        assert_eq!(m.staged(), Vec::<String>::new());
        assert!(fake.trace.iter().all(|s| !s.contains("bootstrap")));
    }
}

// Steps a, b, c: only a regular file at the 0.9 ledger and binary paths (a symlink is never
// followed, even to a file) and only a socket at the 0.9 socket path are removed; without a, b or c
// finding anything, d asks nothing about the group.
#[test]
fn sec7_5_b_c_only_their_own_kind_of_file() {
    let m = Machine::new("kinds");
    fs::create_dir_all(m.path(&format!("PHT/{LABEL}"))).unwrap();
    fs::set_permissions(m.path("PHT"), fs::Permissions::from_mode(0o755)).unwrap();
    m.write("run/caffeinate2.sock", "a regular file");
    m.write("elsewhere", "!disabled\n");
    symlink(m.path("elsewhere"), m.path("db/caffeinate2.lock")).unwrap();
    let mut fake = Fake::new();
    fake.group = Some(NO_MEMBERS);
    assert_eq!(m.install(&mut fake), 0);
    assert!(m.exists(&format!("PHT/{LABEL}")) && m.exists("run/caffeinate2.sock"));
    assert!(m.exists("db/caffeinate2.lock"));
    assert_eq!(
        fs::read_to_string(m.path("elsewhere")).unwrap(),
        "!disabled\n"
    );
    assert_eq!(fake.trace, plain_install_trace(&m));

    let m = Machine::new("blink");
    m.write("elsewhere", "0.9 helper");
    fs::create_dir(m.path("PHT")).unwrap();
    fs::set_permissions(m.path("PHT"), fs::Permissions::from_mode(0o755)).unwrap();
    symlink(m.path("elsewhere"), m.path(&format!("PHT/{LABEL}"))).unwrap();
    let mut fake = Fake::new();
    assert_eq!(m.install(&mut fake), 0);
    assert!(m.exists(&format!("PHT/{LABEL}")) && m.exists("elsewhere"));
    assert_eq!(fake.said, [installed_line()]);
    assert_eq!(fake.said, [installed_line()]);
}

// Step d: a group with members stays, and says so; a failed delete is said too.
#[test]
fn sec7_5_d_the_group_only_without_members() {
    let m = Machine::new("members");
    m.write(&format!("PHT/{LABEL}"), "0.9 helper");
    let mut fake = Fake::new();
    fake.group = Some(NESTED);
    assert_eq!(m.install(&mut fake), 0);
    assert_eq!(fake.count(DSEDITGROUP), 0);
    assert_eq!(
        fake.said,
        [
            "Removed caffeinate2 0.9 helper (binary).".to_owned(),
            "left group caffeinate2 in place (it has members)".to_owned(),
            installed_line()
        ]
    );

    // Output that does not parse rules nothing out.
    let m = Machine::new("unparse");
    m.write(&format!("PHT/{LABEL}"), "0.9 helper");
    let mut fake = Fake::new();
    fake.group = Some("GroupMembership: someone\n");
    assert_eq!(m.install(&mut fake), 0);
    assert_eq!(fake.count(DSEDITGROUP), 0);
    assert_eq!(
        fake.said[1],
        "left group caffeinate2 in place (cannot read its members)"
    );

    let m = Machine::new("delfail");
    m.write(&format!("PHT/{LABEL}"), "0.9 helper");
    let mut fake = Fake::new();
    fake.group = Some(NO_MEMBERS);
    fake.dseditgroup = 1;
    assert_eq!(m.install(&mut fake), 0);
    assert_eq!(
        fake.said,
        [
            "Removed caffeinate2 0.9 helper (binary).".to_owned(),
            installed_line()
        ]
    );
    // A failure goes to stderr, where the admin dialog's caller reads it.
    assert_eq!(
        fake.warned,
        ["left group caffeinate2 in place (dseditgroup failed: Group not found.)"]
    );
}

// A half-removed 0.9 (only its socket left) is finished, the group with it; the 0.9 plist alone is
// "label" and is evidence for nothing else (d needs a, b or c).
#[test]
fn sec7_5_half_removed() {
    let m = Machine::new("half");
    m.socket("run/caffeinate2.sock");
    let mut fake = Fake::new();
    fake.group = Some(NO_MEMBERS);
    assert_eq!(m.install(&mut fake), 0);
    assert_eq!(
        fake.said[0],
        "Removed caffeinate2 0.9 helper (socket, group caffeinate2)."
    );

    let m = Machine::new("label");
    let mut fake = Fake::new();
    m.with_09(&mut Fake::new());
    for rel in [
        "db/caffeinate2.lock".to_owned(),
        format!("PHT/{LABEL}"),
        "run/caffeinate2.sock".to_owned(),
    ] {
        fs::remove_file(m.path(&rel)).unwrap();
    }
    fake.group = Some(NO_MEMBERS);
    assert_eq!(m.install(&mut fake), 0);
    assert_eq!(fake.said[0], "Removed caffeinate2 0.9 helper (label).");
    assert_eq!(fake.count(DSCL), 0);
}

/// An installed 1.0 helper: binary, plist, a left-over socket and the record.
fn installed(name: &str) -> Machine {
    let m = Machine::new(name);
    m.write("PHT/caffeinate2-helper", "helper");
    m.write(&format!("LD/{LABEL}.plist"), "plist");
    m.socket("run/caffeinate2-helper.sock");
    m.write("db/caffeinate2-helper.owned", "");
    m
}

// U2-U5: bootout and wait, clear a disable the daemon left (record present, setting on) with
// read-back, unlink the record, plist, binary and socket.
#[test]
fn u2_to_u5_uninstall() {
    let m = installed("unins");
    let mut fake = Fake::new();
    fake.setting = true;
    assert_eq!(uninstall(&m.lay, &mut fake), 0);
    assert_eq!(
        fake.trace,
        [
            launchctl(&format!("bootout {JOB}")),
            launchctl(&format!("print {JOB}")),
            "read setting".to_owned(),
            "write setting 0".to_owned(),
            "read setting".to_owned(),
        ]
    );
    assert_eq!(fake.said, ["Removed caffeinate2-helper."]);
    assert!(!fake.setting);
    for gone in [
        "PHT/caffeinate2-helper",
        &format!("LD/{LABEL}.plist"),
        "run/caffeinate2-helper.sock",
        "db/caffeinate2-helper.owned",
    ] {
        assert!(!m.exists(gone), "{gone} is left");
    }
    // Nothing left: uninstall again is fine.
    let mut fake = Fake::new();
    assert_eq!(uninstall(&m.lay, &mut fake), 0);
    assert_eq!(fake.said, ["Removed caffeinate2-helper."]);
}

// U3: with the setting already off the record just goes; a clear that fails exits 1 with the pmset
// line and leaves the record (and the install) as evidence; an unreadable setting is cleared.
#[test]
fn u3_the_record_and_the_setting() {
    let m = installed("u3off");
    let mut fake = Fake::new();
    assert_eq!(uninstall(&m.lay, &mut fake), 0);
    assert_eq!(fake.count("write setting 0"), 0);
    assert!(!m.exists("db/caffeinate2-helper.owned"));

    for read_fails in [false, true] {
        let m = installed(if read_fails { "u3unr" } else { "u3fail" });
        let mut fake = Fake::new();
        fake.setting = true;
        fake.write_lands = false;
        fake.read_fails = read_fails;
        assert_eq!(uninstall(&m.lay, &mut fake), 1);
        assert_eq!(fake.warned, [CLEAR_FAILED]);
        assert_eq!(fake.count("write setting 0"), 1);
        assert!(m.exists("db/caffeinate2-helper.owned"));
        assert!(m.exists("PHT/caffeinate2-helper") && m.exists(&format!("LD/{LABEL}.plist")));
        assert_eq!(fake.said, Vec::<String>::new());
    }
}

// U3: a record that says `cleared` (the daemon's clear was confirmed, its removal failed) is
// unlinked without touching the setting: a 1 there is the user's `pmset disablesleep 1`.
#[test]
fn u3_a_cleared_record_leaves_the_setting_alone() {
    let m = installed("u3clr");
    m.write("db/caffeinate2-helper.owned", "cleared -\n");
    let mut fake = Fake::new();
    fake.setting = true;
    assert_eq!(uninstall(&m.lay, &mut fake), 0);
    assert_eq!(fake.count("read setting"), 0);
    assert_eq!(fake.count("write setting 0"), 0);
    assert!(fake.setting);
    assert!(!m.exists("db/caffeinate2-helper.owned"));

    // One that says `set` is the daemon's disable, whatever boot wrote it.
    let m = installed("u3set");
    m.write(
        "db/caffeinate2-helper.owned",
        "set 00000000-0000-0000-0000-000000000000\n",
    );
    let mut fake = Fake::new();
    fake.setting = true;
    assert_eq!(uninstall(&m.lay, &mut fake), 0);
    assert!(!fake.setting);
    assert!(!m.exists("db/caffeinate2-helper.owned"));
}

// Uninstall with steps a-d over 0.9 (a Mac with only 0.9 installed: no 1.0 binary, so `S uninstall`
// runs) stops 0.9's job first, then clears the disable 0.9 owned, since a 0.9 daemon does not
// restore sleep on SIGTERM, and leaves nothing of 0.9 behind.
#[test]
fn u2_then_sec7_5_uninstall_over_a_09_install() {
    let m = Machine::new("un09");
    let mut fake = Fake::new();
    m.with_09(&mut fake);
    assert_eq!(uninstall(&m.lay, &mut fake), 0);
    assert_eq!(
        fake.trace,
        [
            launchctl(&format!("bootout {JOB}")),
            launchctl(&format!("print {JOB}")),
            "read setting".to_owned(),
            "write setting 0".to_owned(),
            "read setting".to_owned(),
            DSCL.to_owned(),
            DSEDITGROUP.to_owned(),
        ]
    );
    assert_eq!(
        fake.said,
        [
            "Removed caffeinate2 0.9 helper (label, binary, socket, ledger, group caffeinate2).",
            "Ended 1 caffeinate2 0.9 hold(s); sleep is back on.",
            "Removed caffeinate2-helper."
        ]
    );
    assert!(fake.warned.is_empty(), "{:?}", fake.warned);
    assert!(!fake.setting, "the disable 0.9 owned is left");
    for gone in [
        "db/caffeinate2.lock",
        &format!("PHT/{LABEL}"),
        "run/caffeinate2.sock",
        &format!("LD/{LABEL}.plist"),
    ] {
        assert!(!m.exists(gone), "{gone} is left");
    }

    // A clear that does not take: exit 1 with the pmset line; the ledger and the plist stay as
    // evidence, and "Removed" is never said.
    let m = Machine::new("un09f");
    let mut fake = Fake::new();
    m.with_09(&mut fake);
    fake.write_lands = false;
    assert_eq!(uninstall(&m.lay, &mut fake), 1);
    assert_eq!(fake.warned, [CLEAR_FAILED]);
    assert_eq!(fake.said, Vec::<String>::new());
    assert!(m.exists("db/caffeinate2.lock") && m.exists(&format!("LD/{LABEL}.plist")));
}

// U2: a job that does not stop ends the uninstall before anything is removed.
#[test]
fn u2_a_helper_that_does_not_stop() {
    let m = installed("u2");
    let mut fake = Fake::new();
    fake.job = Job::Stuck;
    assert_eq!(uninstall(&m.lay, &mut fake), 1);
    assert_eq!(
        fake.warned,
        [
            "the helper did not stop; run: sudo launchctl bootout system/com.randomblock1.caffeinate2.helper"
        ]
    );
    assert!(m.exists("PHT/caffeinate2-helper") && m.exists("db/caffeinate2-helper.owned"));
}

// The 0.9 leftovers, the two directories (I3) and the staging names (I4), from the PROD values
// (typed here only to derive paths; nothing acts on them).
#[test]
fn sec2_3_paths_derive_from_the_prod_instance() {
    let inst = Instance {
        socket: PathBuf::from("/var/run/caffeinate2-helper.sock"),
        record: PathBuf::from("/var/db/caffeinate2-helper.owned"),
        kind: InstanceKind::Prod {
            label: LABEL,
            plist: PathBuf::from(
                "/Library/LaunchDaemons/com.randomblock1.caffeinate2.helper.plist",
            ),
            binary: PathBuf::from("/Library/PrivilegedHelperTools/caffeinate2-helper"),
        },
    };
    let lay = Layout::of(&inst).unwrap();
    let p = PathBuf::from;
    assert_eq!(lay.tools_dir, p("/Library/PrivilegedHelperTools"));
    assert_eq!(lay.daemons_dir, p("/Library/LaunchDaemons"));
    assert_eq!(
        lay.old_binary,
        p("/Library/PrivilegedHelperTools/com.randomblock1.caffeinate2.helper")
    );
    assert_eq!(lay.old_socket, p("/var/run/caffeinate2.sock"));
    assert_eq!(lay.old_lock, p("/var/db/caffeinate2.lock"));

    assert_eq!(Layout::of(&Instance::dev(Path::new("/d"))), None);
    let relative = Instance {
        record: PathBuf::from("db/owned"),
        ..inst
    };
    assert_eq!(Layout::of(&relative), None);
}
