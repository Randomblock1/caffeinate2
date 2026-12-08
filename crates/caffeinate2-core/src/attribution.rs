//! `caffeinate2_core::attribution`: who an assertion really belongs to, shared by the tray's watcher
//! and `caff status`. For each assertion it finds the subject process, the program key
//! (`app:<bundle id>` or `cmd:<name>`), the display name and whether the program is a system
//! program (`is_system`). Pure over its own input types, so the fixture tests (`r_a*`) run
//! without IOKit.
//!
//! The chain, for an assertion held by pid H:
//! 1. The subject is the first that applies:
//!    - the assertion's on-behalf-of pid, when that process is alive;
//!    - for a caffeinate-family H (exec basename `caffeinate`, `caffeinate2` or `caff`) whose
//!      Details name a utility (`caffeinate make`), H's parent under the utility's name:
//!      caffeinate's forked child holds the assertions while its parent execs the utility;
//!    - a caffeinate-family H that names no utility and whose parent is launchd (orphan) or a
//!      shell (typed by the user) is the program itself, `cmd:caffeinate` or `cmd:caffeinate2`;
//!    - any other caffeinate-family H names its parent;
//!    - anything else is the holder itself.
//! 2. A subject inside an `.app` with a bundle id is `app:<bundle id>`, named after the bundle, so
//!    helper processes become their app.
//! 3. Otherwise it is `cmd:<basename of argv[0]>`, with an interpreter's or shell's program
//!    appended (`python3 train.py`, `python3 -m pytest` as `python3 pytest`, `bash train.sh`);
//!    inline code (`python3 -c`, `zsh -c`) appends nothing.
//! 4. [`merge`] unions the holders with the same key.
//!
//! [`Attributor`] caches argv and the app bundle per process identity, reading argv only when a
//! name needs it, and each bundle once per `.app` directory. The process facts are the library's `ProcessInfo` and `AppBundle`; callers
//! turn each `AssertionInfo` into a [`Holder`] (the live reads are in [`live`], the one child
//! that reads the system), and decide which assertions qualify. Attribution never excludes a
//! program for what it holds: only the system rules do.

pub mod live;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

pub use libcaff::{AppBundle, ProcessInfo};

/// A program's identity in the persisted form `app:<bundle id>` or `cmd:<name>`. Ignore rules and
/// `caff status`'s `app.key` use it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ProgramKey(String);

impl ProgramKey {
    /// `app:<bundle id>`.
    #[must_use]
    pub fn app(bundle_id: &str) -> Self {
        Self(format!("app:{bundle_id}"))
    }

    /// `cmd:<name>`.
    #[must_use]
    pub fn cmd(name: &str) -> Self {
        Self(format!("cmd:{name}"))
    }

    /// The persisted form, as an ignore rule's `program` holds it; `None` unless it is `app:` or
    /// `cmd:` followed by at least one character.
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        let rest = s.strip_prefix("app:").or_else(|| s.strip_prefix("cmd:"))?;
        (!rest.is_empty()).then(|| Self(s.to_owned()))
    }

    /// The persisted form.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ProgramKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Reads about running processes. The tray and `caff status` implement it over the library
/// (`ProcessInfo::of`, `KERN_PROCARGS2`, `ProcessInfo::app_bundle`); tests over a fixture table.
pub trait Processes {
    /// The process, or `None` when it is gone or cannot be described.
    fn info(&self, pid: i32) -> Option<ProcessInfo>;
    /// The argv of process `pid`, owned by `uid` (its [`ProcessInfo::uid`]); `None` when
    /// unreadable (other users' processes). Read only when a name needs it.
    fn argv(&self, pid: i32, uid: u32) -> Option<Vec<String>>;
    /// The outermost `.app` containing `exe`, if any.
    fn app(&self, exe: &Path) -> Option<AppBundle>;
}

/// One assertion's attribution facts (`AssertionInfo::{pid, on_behalf_of_pid, details}`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Holder<'a> {
    pub pid: i32,
    pub on_behalf_of: Option<i32>,
    pub details: Option<&'a str>,
}

/// Who is looking: the system rules depend on it (the uid, `~/Applications`, the tray's pid).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Viewer {
    /// `getuid()` of the caller.
    pub uid: u32,
    /// The menu bar app's pid: the tray's own, or the running tray's for `caff status`.
    pub tray_pid: Option<i32>,
    /// For `~/Applications`; `None` leaves that folder out.
    pub home: Option<PathBuf>,
}

/// How the subject was found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Via {
    /// The assertion's on-behalf pid.
    OnBehalfOf,
    /// The parent of a caffeinate-family holder.
    Parent,
    /// A caffeinate-family holder whose parent is launchd.
    Orphan,
    /// A caffeinate-family holder typed in a shell.
    Typed,
    /// The holder itself.
    Itself,
}

/// The program an assertion belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attribution {
    /// The subject pid S.
    pub subject: i32,
    pub key: ProgramKey,
    pub name: String,
    /// Set exactly when `key` is `app:`; the tray draws its icon.
    pub app: Option<AppBundle>,
    /// The subject's executable (`ProcessInfo::path`), as read during the poll.
    pub path: Option<PathBuf>,
    pub via: Via,
    /// System programs are not listed and never in Lid-Closed Mode.
    pub system: bool,
}

/// Holders with the same key, merged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Merged<K> {
    pub key: ProgramKey,
    pub name: String,
    pub app: Option<AppBundle>,
    /// Subject pids.
    pub pids: BTreeSet<i32>,
    pub kinds: BTreeSet<K>,
}

/// Merges attributed assertions, each with its kind, into one entry per key. System programs are
/// left out, because they are never listed.
pub fn merge<K: Ord>(
    items: impl IntoIterator<Item = (Attribution, K)>,
) -> BTreeMap<ProgramKey, Merged<K>> {
    let mut out: BTreeMap<ProgramKey, Merged<K>> = BTreeMap::new();
    for (a, kind) in items {
        if a.system {
            continue;
        }
        let entry = out.entry(a.key.clone()).or_insert_with(|| Merged {
            key: a.key,
            name: a.name,
            app: a.app,
            pids: BTreeSet::new(),
            kinds: BTreeSet::new(),
        });
        entry.pids.insert(a.subject);
        entry.kinds.insert(kind);
    }
    out
}

/// The attribution chain with its per-process cache. Keep one across polls: argv and the app
/// bundle are read once per process identity, `(pid, started)` when `started` is known, else
/// `(pid, path)`.
#[derive(Debug, Default)]
pub struct Attributor {
    cache: HashMap<i32, Described>,
    /// By outermost `.app` directory ([`AppBundle::outermost_path`]): an app's helpers share it.
    apps: HashMap<PathBuf, Option<AppBundle>>,
}

#[derive(Debug, Clone)]
struct Described {
    info: ProcessInfo,
    /// `None` until a name needs it, then what [`Processes::argv`] returned (empty when
    /// unreadable: a name then falls back to the process name).
    argv: Option<Vec<String>>,
    app: Option<AppBundle>,
}

impl Described {
    /// The argv when it was read and readable, else empty.
    fn argv(&self) -> &[String] {
        self.argv.as_deref().unwrap_or_default()
    }
}

impl Attributor {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Attributes every holder of one poll, in order. `None` marks a holder skipped for this poll
    /// because a process it needs cannot be read. Cache entries for pids this poll did not look
    /// at are dropped.
    pub fn poll(
        &mut self,
        holders: &[Holder<'_>],
        procs: &impl Processes,
        viewer: &Viewer,
    ) -> Vec<Option<Attribution>> {
        let _span = caffeinate2_sys::signpost::Span::begin(c"attribution");
        let mut lookup = Lookup {
            cache: &mut self.cache,
            fresh: HashSet::new(),
            apps: &mut self.apps,
            apps_seen: HashSet::new(),
            procs,
        };
        let out = holders
            .iter()
            .map(|h| attribute(h, &mut lookup, viewer))
            .collect();
        let (fresh, apps_seen) = (lookup.fresh, lookup.apps_seen);
        self.cache.retain(|pid, _| fresh.contains(pid));
        self.apps.retain(|dir, _| apps_seen.contains(dir));
        out
    }
}

struct Lookup<'c, P> {
    cache: &'c mut HashMap<i32, Described>,
    /// Pids read during this poll; each is read at most once per poll.
    fresh: HashSet<i32>,
    apps: &'c mut HashMap<PathBuf, Option<AppBundle>>,
    /// The `.app` directories of the processes this poll looked at; the others are dropped.
    apps_seen: HashSet<PathBuf>,
    procs: &'c P,
}

impl<P: Processes> Lookup<'_, P> {
    fn get(&mut self, pid: i32) -> Option<Described> {
        if self.fresh.contains(&pid) {
            return self.cache.get(&pid).cloned();
        }
        self.fresh.insert(pid);
        let Some(info) = self.procs.info(pid) else {
            self.cache.remove(&pid);
            return None;
        };
        // The path is compared too, because an exec keeps the pid and the start time.
        let reuse = self
            .cache
            .get(&pid)
            .is_some_and(|d| identity(&d.info) == identity(&info) && d.info.path == info.path);
        if reuse {
            if let Some(d) = self.cache.get_mut(&pid) {
                if let Some(app) = &d.app {
                    self.apps_seen.insert(app.path.clone());
                }
                d.info = info;
            }
        } else {
            let app = info.path.as_deref().and_then(|exe| self.app(exe));
            self.cache.insert(
                pid,
                Described {
                    info,
                    argv: None,
                    app,
                },
            );
        }
        self.cache.get(&pid).cloned()
    }

    /// The outermost `.app` of `exe`, read once per directory while processes of it are seen.
    fn app(&mut self, exe: &Path) -> Option<AppBundle> {
        let dir = AppBundle::outermost_path(exe)?;
        let app = if let Some(known) = self.apps.get(&dir) {
            known.clone()
        } else {
            let read = self.procs.app(exe);
            self.apps.insert(dir.clone(), read.clone());
            read
        };
        self.apps_seen.insert(dir);
        app
    }

    /// `d` with its argv, read now (and cached for its identity) when not read yet. `d` comes
    /// from [`Lookup::get`] in this poll, so the cache entry of its pid is its own.
    fn with_argv(&mut self, mut d: Described) -> Described {
        if d.argv.is_none() {
            let argv = self.procs.argv(d.info.pid, d.info.uid).unwrap_or_default();
            if let Some(cached) = self.cache.get_mut(&d.info.pid) {
                cached.argv = Some(argv.clone());
            }
            d.argv = Some(argv);
        }
        d
    }
}

#[derive(PartialEq, Eq)]
enum Identity<'a> {
    Started(SystemTime),
    Path(Option<&'a Path>),
}

fn identity(p: &ProcessInfo) -> Identity<'_> {
    match p.started {
        Some(t) => Identity::Started(t),
        None => Identity::Path(p.path.as_deref()),
    }
}

/// How caffeinate's utility-mode Details start:
/// `caffeinate asserting on behalf of '<utility>' (pid <ppid>)`.
const UTILITY_PREFIX: &str = "caffeinate asserting on behalf of '";
/// Shells, by `argv[0]` basename with a login shell's leading `-` stripped. A caffeinate-family
/// holder whose parent is one was typed by the user, so it is the program itself.
const SHELLS: [&str; 9] = [
    "sh", "bash", "zsh", "fish", "dash", "ksh", "tcsh", "csh", "nu",
];
/// How an interpreter's options name its program: the first non-option argument is the script
/// (`python3 train.py`), unless an option gives inline code (`python3 -c`: no script) or the
/// program itself (`python3 -m pytest`, `java -jar app.jar`). Options that take a value
/// (`java -cp lib Main`) skip it.
struct Interpreter {
    /// The command name; versioned forms (`python3.13`, `node22`) match too.
    name: &'static str,
    /// Options whose value is inline code.
    code: &'static [&'static str],
    /// Options whose value is the program.
    program: &'static [&'static str],
    /// Other options that take a value.
    value: &'static [&'static str],
    /// Single-letter options combine (`python3 -uc …`, `sh -ec …`).
    clusters: bool,
}

const fn interp(
    name: &'static str,
    code: &'static [&'static str],
    program: &'static [&'static str],
    value: &'static [&'static str],
    clusters: bool,
) -> Interpreter {
    Interpreter {
        name,
        code,
        program,
        value,
        clusters,
    }
}

/// Interpreters and shells whose script is appended to the name, so `python3 train.py` and
/// `bash train.sh` are told apart from other runs of the same interpreter.
const INTERPRETERS: [Interpreter; 17] = [
    interp(
        "python",
        &["-c"],
        &["-m"],
        &["-W", "-X", "--check-hash-based-pycs"],
        true,
    ),
    interp(
        "node",
        &["-e", "--eval", "-p", "--print"],
        &[],
        &[
            "-r",
            "--require",
            "--import",
            "--loader",
            "--experimental-loader",
            "-C",
            "--conditions",
            "--input-type",
            "--title",
            "--env-file",
        ],
        false,
    ),
    interp("ruby", &["-e"], &[], &["-I", "-r", "-C", "-E"], true),
    interp("perl", &["-e", "-E"], &[], &["-I"], true),
    interp("bun", &["-e", "--eval", "-p", "--print"], &[], &[], false),
    interp("deno", &[], &[], &[], false),
    interp(
        "java",
        &[],
        &["-jar", "-m", "--module"],
        &[
            "-cp",
            "-classpath",
            "--class-path",
            "-p",
            "--module-path",
            "--add-modules",
            "--add-opens",
            "--add-exports",
            "--source",
        ],
        false,
    ),
    interp("osascript", &["-e"], &[], &["-l", "-s"], false),
    interp("sh", &["-c"], &[], &["-o"], true),
    interp(
        "bash",
        &["-c"],
        &[],
        &["-o", "-O", "--rcfile", "--init-file"],
        true,
    ),
    interp("zsh", &["-c"], &[], &["-o"], true),
    interp("dash", &["-c"], &[], &["-o"], true),
    interp("ksh", &["-c"], &[], &["-o"], true),
    interp(
        "fish",
        &["-c", "--command"],
        &[],
        &["-C", "--init-command"],
        true,
    ),
    interp("tcsh", &["-c"], &[], &[], true),
    interp("csh", &["-c"], &[], &[], true),
    interp(
        "nu",
        &["-c", "--commands"],
        &[],
        &["--config", "--env-config"],
        false,
    ),
];
#[derive(Clone, Copy)]
enum Opt {
    Code,
    Program,
    Value,
}

impl Interpreter {
    fn opt(&self, name: &str) -> Option<Opt> {
        [
            (self.code, Opt::Code),
            (self.program, Opt::Program),
            (self.value, Opt::Value),
        ]
        .into_iter()
        .find_map(|(names, opt)| names.contains(&name).then_some(opt))
    }

    /// The single-letter option `-<c>`, when one takes code, the program or a value.
    fn short(&self, c: char) -> Option<Opt> {
        let mut buf = [0; 4];
        let letter = c.encode_utf8(&mut buf);
        [
            (self.code, Opt::Code),
            (self.program, Opt::Program),
            (self.value, Opt::Value),
        ]
        .into_iter()
        .find_map(|(names, opt)| {
            names
                .iter()
                .any(|n| n.strip_prefix('-') == Some(letter))
                .then_some(opt)
        })
    }

    /// The program `args` (the argv after the interpreter's own) run: the first non-option
    /// argument, or the value of a program option; `None` for inline code, standard input or
    /// no argument.
    fn script<'a>(&self, args: &'a [String]) -> Option<&'a str> {
        let mut args = args.iter().map(String::as_str);
        while let Some(arg) = args.next() {
            if arg == "--" {
                return args.next().filter(|a| *a != "-");
            }
            if !arg.starts_with('-') {
                return Some(arg);
            }
            if arg == "-" {
                return None;
            }
            let (opt, attached) = match arg.split_once('=') {
                Some((name, value)) if arg.starts_with("--") => (self.opt(name), Some(value)),
                _ => match self.opt(arg) {
                    Some(opt) => (Some(opt), None),
                    None if self.clusters && !arg.starts_with("--") => self.cluster(arg),
                    None => (None, None),
                },
            };
            match opt {
                Some(Opt::Code) => return None,
                Some(Opt::Program) => return attached.or_else(|| args.next()),
                Some(Opt::Value) if attached.is_none() => {
                    args.next();
                }
                Some(Opt::Value) | None => {}
            }
        }
        None
    }

    /// The first option of a cluster (`-uc`, `-mpytest`) that takes something, with the rest of
    /// the cluster as its value when there is any.
    fn cluster<'a>(&self, arg: &'a str) -> (Option<Opt>, Option<&'a str>) {
        let letters = &arg[1..];
        for (i, c) in letters.char_indices() {
            if let Some(opt) = self.short(c) {
                let rest = &letters[i + c.len_utf8()..];
                return (Some(opt), (!rest.is_empty()).then_some(rest));
            }
        }
        (None, None)
    }
}

/// The interpreter `word` names, versioned forms included: `python3`, `python3.13`, `node22`.
fn interpreter(word: &str) -> Option<&'static Interpreter> {
    INTERPRETERS.iter().find(|i| {
        word.strip_prefix(i.name).is_some_and(|version| {
            version.is_empty()
                || (version.starts_with(|c: char| c.is_ascii_digit())
                    && version.chars().all(|c| c.is_ascii_digit() || c == '.'))
        })
    })
}

/// Where the executables of system programs outside any `.app` live. `/usr/bin` and `/bin` are not
/// here: the user runs those tools. Like [`APP_FOLDERS`], the list is fixed: a new case becomes an
/// ignore rule, not an entry.
const SYSTEM_PREFIXES: [&str; 6] = [
    "/System/",
    "/usr/libexec/",
    "/usr/sbin/",
    "/sbin/",
    "/Library/Apple/",
    "/System/Volumes/Preboot/Cryptexes/",
];
/// The folders users install apps into, with `~/Applications` (from [`Viewer::home`]). An Apple
/// `.app` directly in one is one the user installed (Xcode, Logic Pro); anywhere else it ships with
/// macOS, which covers the bundled apps in `/System/Applications` and Safari's cryptex (Music,
/// Siri, Safari) as well as agents such as `AirPlayUIAgent` and `ControlCenter`.
const APP_FOLDERS: [&str; 2] = ["/Applications", "/Applications/Utilities"];

fn attribute<P: Processes>(
    h: &Holder<'_>,
    lookup: &mut Lookup<'_, P>,
    viewer: &Viewer,
) -> Option<Attribution> {
    // A live B is the subject whatever H is, so H need not be readable then.
    if let Some(subject) = h.on_behalf_of.and_then(|b| lookup.get(b)) {
        return Some(program(lookup, subject, Via::OnBehalfOf, None, viewer));
    }
    let holder = lookup.get(h.pid)?;
    let Some(tool) = caffeinate_family(&holder.info) else {
        return Some(program(lookup, holder, Via::Itself, None, viewer));
    };
    let ppid = holder.info.ppid;
    let details = h.details.unwrap_or("");
    if let Some(utility) = utility_in_details(details, ppid) {
        let subject = lookup.get(ppid)?;
        let name = basename(utility);
        let name = (!name.is_empty()).then_some(name);
        return Some(program(lookup, subject, Via::Parent, name, viewer));
    }
    if !details.starts_with(UTILITY_PREFIX) {
        let via = if ppid == 1 {
            Some(Via::Orphan)
        } else {
            // A process of an app is no shell: its argv need not be read.
            let parent = lookup.get(ppid).filter(|p| !in_app(p));
            let parent = parent.map(|p| lookup.with_argv(p));
            parent.filter(is_shell).map(|_| Via::Typed)
        };
        if let Some(via) = via {
            return Some(Attribution {
                subject: holder.info.pid,
                key: ProgramKey::cmd(tool),
                name: tool.to_owned(),
                app: None,
                path: holder.info.path.clone(),
                via,
                system: is_system(&holder, viewer),
            });
        }
    }
    let subject = lookup.get(ppid)?;
    Some(program(lookup, subject, Via::Parent, None, viewer))
}

/// The key and name of subject `s`: its app when it is in an `.app` with a bundle id, else its
/// command. `word` replaces argv[0]'s basename.
fn program<P: Processes>(
    lookup: &mut Lookup<'_, P>,
    s: Described,
    via: Via,
    word: Option<&str>,
    viewer: &Viewer,
) -> Attribution {
    let system = is_system(&s, viewer);
    if let Some(app) = s.app.as_ref().filter(|a| a.bundle_id.is_some()) {
        let id = app.bundle_id.as_deref().unwrap_or_default();
        return Attribution {
            subject: s.info.pid,
            key: ProgramKey::app(id),
            name: app.name.clone(),
            app: Some(app.clone()),
            path: s.info.path,
            via,
            system,
        };
    }
    // argv names a command, unless `word` does and is no interpreter (whose script it adds).
    let s = if word.is_some_and(|w| interpreter(w).is_none()) {
        s
    } else {
        lookup.with_argv(s)
    };
    let name = command_name(&s, word);
    Attribution {
        subject: s.info.pid,
        key: ProgramKey::cmd(&name),
        name,
        app: None,
        path: s.info.path,
        via,
        system,
    }
}

fn command_name(s: &Described, word: Option<&str>) -> String {
    let argv = s.argv();
    let word = word
        .or_else(|| argv.first().map(|a| basename(a)).filter(|w| !w.is_empty()))
        .unwrap_or(&s.info.name);
    let program = interpreter(word)
        .and_then(|i| i.script(argv.get(1..).unwrap_or_default()))
        .map(basename)
        .filter(|b| !b.is_empty());
    match program {
        Some(program) => format!("{word} {program}"),
        None => word.to_owned(),
    }
}

/// `caffeinate`, `caffeinate2` or `caff` when `p`'s executable has that basename.
fn caffeinate_family(p: &ProcessInfo) -> Option<&'static str> {
    let exe = p
        .path
        .as_deref()
        .and_then(Path::file_name)
        .and_then(|n| n.to_str());
    match exe.unwrap_or(&p.name) {
        "caffeinate" => Some("caffeinate"),
        "caffeinate2" => Some("caffeinate2"),
        "caff" => Some("caff"),
        _ => None,
    }
}

/// `<u>` from the utility-mode Details `caffeinate asserting on behalf of '<u>' (pid <ppid>)`,
/// only when the pid in it is the holder's parent.
fn utility_in_details(details: &str, ppid: i32) -> Option<&str> {
    let rest = details.strip_prefix(UTILITY_PREFIX)?.strip_suffix(')')?;
    let (utility, pid_text) = rest.rsplit_once("' (pid ")?;
    (pid_text.parse::<i32>().ok()? == ppid).then_some(utility)
}

fn in_app(p: &Described) -> bool {
    p.app.as_ref().is_some_and(|a| a.bundle_id.is_some())
}

fn is_shell(p: &Described) -> bool {
    let argv0 = p.argv().first();
    let word = basename(argv0.unwrap_or(&p.info.name));
    SHELLS.contains(&word.strip_prefix('-').unwrap_or(word))
}

fn basename(s: &str) -> &str {
    s.trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or_default()
}

/// Whether `s` is a system program, never listed or in Lid-Closed Mode. Any one of these makes it
/// one:
/// 1. it runs as another user than the viewer (root daemons, other users' sessions);
/// 2. it is in no `.app` with a bundle id and its executable is under one of
///    [`SYSTEM_PREFIXES`];
/// 3. its outermost `.app` has a `com.apple.` bundle id, is not directly in one of the
///    [`APP_FOLDERS`], and is not Finder;
/// 4. it is the menu bar app itself.
fn is_system(s: &Described, viewer: &Viewer) -> bool {
    if s.info.uid != viewer.uid || viewer.tray_pid == Some(s.info.pid) {
        return true;
    }
    // A `.app` without a bundle id names nothing, so the executable's folder decides.
    let Some(app) = s.app.as_ref().filter(|a| a.bundle_id.is_some()) else {
        let path = s.info.path.as_deref().and_then(Path::to_str);
        return path.is_some_and(|p| SYSTEM_PREFIXES.iter().any(|pre| p.starts_with(pre)));
    };
    let apple = app
        .bundle_id
        .as_deref()
        .is_some_and(|id| id.starts_with("com.apple."));
    let finder = app.bundle_id.as_deref() == Some("com.apple.finder");
    let folder = app.path.parent();
    let home_apps = viewer.home.as_ref().map(|h| h.join("Applications"));
    let in_app_folder = folder.is_some_and(|f| {
        APP_FOLDERS.iter().any(|a| f == Path::new(a)) || home_apps.as_deref() == Some(f)
    });
    apple && !in_app_folder && !finder
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::time::Duration;

    const UID: u32 = 501;
    const TRAY: i32 = 3311;
    const ZSH: i32 = 800;

    /// A synthetic process table: pid → (process, argv), and the bundle ids of the `.app`s in it.
    #[derive(Default)]
    struct Table {
        procs: HashMap<i32, (ProcessInfo, Option<Vec<String>>)>,
        bundles: HashMap<PathBuf, String>,
        argv_reads: Cell<usize>,
        app_reads: Cell<usize>,
    }

    impl Table {
        fn with_shell() -> Self {
            let mut t = Self::default();
            t.add(ZSH, 700, UID, "/bin/zsh", &["-zsh"]);
            t
        }

        fn add(&mut self, pid: i32, parent: i32, uid: u32, path: &str, argv: &[&str]) -> &mut Self {
            let name: String = basename(path).chars().take(16).collect();
            let started = (uid == UID).then(|| SystemTime::UNIX_EPOCH + Duration::from_secs(1000));
            let argv = (uid == UID).then(|| argv.iter().map(|&a| a.to_owned()).collect());
            let mut p = ProcessInfo::new(pid, parent, uid, name).with_path(path);
            p.started = started;
            self.procs.insert(pid, (p, argv));
            self
        }

        fn bundle(&mut self, app: &str, id: &str) -> &mut Self {
            self.bundles.insert(PathBuf::from(app), id.to_owned());
            self
        }
    }

    impl Processes for Table {
        fn info(&self, pid: i32) -> Option<ProcessInfo> {
            self.procs.get(&pid).map(|(p, _)| p.clone())
        }
        fn argv(&self, pid: i32, _uid: u32) -> Option<Vec<String>> {
            self.argv_reads.set(self.argv_reads.get() + 1);
            self.procs.get(&pid).and_then(|(_, a)| a.clone())
        }
        fn app(&self, exe: &Path) -> Option<AppBundle> {
            self.app_reads.set(self.app_reads.get() + 1);
            let mut outer = PathBuf::new();
            for c in exe.components() {
                outer.push(c);
                if outer
                    .extension()
                    .is_some_and(|e| e.as_encoded_bytes().eq_ignore_ascii_case(b"app"))
                {
                    let name = outer.file_stem()?.to_str()?.to_owned();
                    let bundle_id = self.bundles.get(&outer).cloned();
                    return Some(AppBundle::new(outer, name, bundle_id));
                }
            }
            None
        }
    }

    fn viewer() -> Viewer {
        Viewer {
            uid: UID,
            tray_pid: Some(TRAY),
            home: Some(PathBuf::from("/Users/u")),
        }
    }

    fn one(t: &Table, pid: i32, on_behalf_of: Option<i32>, details: &str) -> Attribution {
        let h = Holder {
            pid,
            on_behalf_of,
            details: Some(details),
        };
        Attributor::new()
            .poll(&[h], t, &viewer())
            .remove(0)
            .expect("attributed")
    }

    /// Checks a fixture row: key, name, and not system, so App Watcher may hold it.
    fn watchable(a: &Attribution, key: &str, name: &str) {
        assert_eq!(a.key.as_str(), key);
        assert_eq!(a.name, name);
        assert!(!a.system, "{a:?} must be watchable, not system");
    }

    #[test]
    fn r_a1_caffeinate_w_on_behalf_of_an_app() {
        let mut t = Table::with_shell();
        let exe = "/Applications/T3 Code (Beta).app/Contents/MacOS/T3 Code (Beta)";
        t.add(81734, 1, UID, exe, &[exe])
            .bundle("/Applications/T3 Code (Beta).app", "dev.t3.code");
        t.add(
            900,
            ZSH,
            UID,
            "/usr/bin/caffeinate",
            &["caffeinate", "-w", "81734"],
        );
        let a = one(
            &t,
            900,
            Some(81734),
            "caffeinate asserting on behalf of Process ID 81734",
        );
        watchable(&a, "app:dev.t3.code", "T3 Code (Beta)");
        assert_eq!(a.via, Via::OnBehalfOf);
        assert_eq!(a.subject, 81734);
        assert_eq!(
            a.app.map(|b| b.path),
            Some(PathBuf::from("/Applications/T3 Code (Beta).app"))
        );
    }

    #[test]
    fn r_a2_caffeinate_started_by_claude() {
        let mut t = Table::with_shell();
        t.add(
            63750,
            ZSH,
            UID,
            "/Users/u/.local/share/claude/versions/2.1.329",
            &["claude"],
        );
        t.add(
            910,
            63750,
            UID,
            "/usr/bin/caffeinate",
            &["caffeinate", "-i", "-t", "300"],
        );
        let a = one(&t, 910, None, "caffeinate asserting for 300 secs");
        watchable(&a, "cmd:claude", "claude");
        assert_eq!((a.via, a.subject), (Via::Parent, 63750));
    }

    #[test]
    fn r_a3_caffeinate_typed_in_zsh() {
        let mut t = Table::with_shell();
        t.add(920, ZSH, UID, "/usr/bin/caffeinate", &["caffeinate", "-i"]);
        let a = one(&t, 920, None, "caffeinate asserting forever");
        watchable(&a, "cmd:caffeinate", "caffeinate");
        assert_eq!((a.via, a.subject), (Via::Typed, 920));
    }

    #[test]
    fn r_a4_caffeinate_and_caffeinate2_running_make() {
        for exe in ["/usr/bin/caffeinate", "/Users/u/.cargo/bin/caffeinate2"] {
            let mut t = Table::with_shell();
            t.add(4242, ZSH, UID, "/usr/bin/make", &["make"]);
            t.add(4243, 4242, UID, exe, &[exe, "-i", "make"]);
            let a = one(
                &t,
                4243,
                None,
                "caffeinate asserting on behalf of 'make' (pid 4242)",
            );
            watchable(&a, "cmd:make", "make");
            assert_eq!((a.via, a.subject), (Via::Parent, 4242));
        }
    }

    #[test]
    fn r_a5_orphaned_caffeinate() {
        let mut t = Table::with_shell();
        t.add(930, 1, UID, "/usr/bin/caffeinate", &["caffeinate"]);
        let a = one(&t, 930, None, "caffeinate asserting forever");
        watchable(&a, "cmd:caffeinate", "caffeinate");
        assert_eq!(a.via, Via::Orphan);
    }

    #[test]
    fn r_a6_chrome_renderer_helper_is_chrome() {
        let mut t = Table::with_shell();
        let exe = "/Applications/Google Chrome.app/Contents/Frameworks/Google Chrome \
                   Framework.framework/Versions/131.0.6778.86/Helpers/Google Chrome Helper \
                   (Renderer).app/Contents/MacOS/Google Chrome Helper (Renderer)";
        t.add(5100, 5000, UID, exe, &[exe, "--type=renderer"]);
        t.bundle("/Applications/Google Chrome.app", "com.google.Chrome");
        let a = one(&t, 5100, None, "WebRTC has active PeerConnections");
        watchable(&a, "app:com.google.Chrome", "Google Chrome");
        assert_eq!(a.via, Via::Itself);
    }

    #[test]
    fn r_a7_coreaudiod_on_behalf_of_spotify() {
        let mut t = Table::with_shell();
        t.add(
            812,
            1,
            UID,
            "/Applications/Spotify.app/Contents/MacOS/Spotify",
            &["Spotify"],
        );
        t.bundle("/Applications/Spotify.app", "com.spotify.client");
        t.add(300, 1, 202, "/usr/sbin/coreaudiod", &[]);
        let a = one(
            &t,
            300,
            Some(812),
            "com.apple.audio.context123.preventuseridlesleep",
        );
        watchable(&a, "app:com.spotify.client", "Spotify");
    }

    #[test]
    fn r_a8_apps_that_ship_with_macos_are_system() {
        let mut t = Table::with_shell();
        for (pid, app, exe, id) in [
            (
                1500,
                "/System/Volumes/Preboot/Cryptexes/App/System/Applications/Safari.app",
                "Safari",
                "com.apple.Safari",
            ),
            (
                1501,
                "/System/Applications/Siri AI.app",
                "Siri AI",
                "com.apple.campo",
            ),
            (
                1502,
                "/System/Applications/Music.app",
                "Music",
                "com.apple.Music",
            ),
            (
                1503,
                "/System/Applications/Utilities/Terminal.app",
                "Terminal",
                "com.apple.Terminal",
            ),
        ] {
            t.add(pid, 1, UID, &format!("{app}/Contents/MacOS/{exe}"), &[exe]);
            t.bundle(app, id);
            assert!(one(&t, pid, None, "").system, "{app}");
        }
    }

    #[test]
    fn r_a9_airplay_ui_agent_is_system() {
        let mut t = Table::with_shell();
        let app = "/System/Library/CoreServices/AirPlayUIAgent.app";
        t.add(
            1600,
            1,
            UID,
            &format!("{app}/Contents/MacOS/AirPlayUIAgent"),
            &["AirPlayUIAgent"],
        );
        t.bundle(app, "com.apple.AirPlayUIAgent");
        assert!(one(&t, 1600, None, "").system);
    }

    #[test]
    fn r_a10_finder_is_not_system() {
        let mut t = Table::with_shell();
        let app = "/System/Library/CoreServices/Finder.app";
        t.add(
            1700,
            1,
            UID,
            &format!("{app}/Contents/MacOS/Finder"),
            &["Finder"],
        );
        t.bundle(app, "com.apple.finder");
        watchable(
            &one(&t, 1700, None, "Copying files"),
            "app:com.apple.finder",
            "Finder",
        );
    }

    #[test]
    fn r_a11_powerd_and_another_users_holder_are_system() {
        let mut t = Table::with_shell();
        t.add(
            90,
            1,
            0,
            "/System/Library/CoreServices/powerd.bundle/powerd",
            &[],
        );
        t.add(
            2000,
            1,
            502,
            "/Applications/Spotify.app/Contents/MacOS/Spotify",
            &[],
        );
        t.bundle("/Applications/Spotify.app", "com.spotify.client");
        assert!(one(&t, 90, None, "").system);
        assert!(one(&t, 2000, None, "").system);
    }

    #[test]
    fn r_a12_python3_train_py_from_zsh() {
        let mut t = Table::with_shell();
        let exe = "/opt/homebrew/Cellar/python@3.13/3.13.1/bin/python3.13";
        t.add(
            5500,
            ZSH,
            UID,
            exe,
            &["python3", "-u", "ml/train.py", "--epochs", "3"],
        );
        let a = one(&t, 5500, None, "");
        watchable(&a, "cmd:python3 train.py", "python3 train.py");
    }

    #[test]
    fn r_a13_caff_on_behalf_of_make() {
        let mut t = Table::with_shell();
        t.add(
            6000,
            ZSH,
            UID,
            "/Users/u/.cargo/bin/caff",
            &["caff", "-i", "make"],
        );
        t.add(6001, 6000, UID, "/usr/bin/make", &["make"]);
        watchable(&one(&t, 6000, Some(6001), "caff: make"), "cmd:make", "make");
    }

    #[test]
    fn r_a13_the_trays_own_pid_is_filtered() {
        let mut t = Table::with_shell();
        t.add(
            TRAY,
            1,
            UID,
            "/Users/u/.cargo/bin/caffeinate2-tray",
            &["caffeinate2-tray"],
        );
        assert!(one(&t, TRAY, None, "Kept awake from the menu bar").system);
    }

    #[test]
    fn r_a14_caffeinate_running_a_script_is_named_after_the_script() {
        let mut t = Table::with_shell();
        t.add(7000, ZSH, UID, "/bin/bash", &["/bin/bash", "./train.sh"]);
        t.add(
            7001,
            7000,
            UID,
            "/usr/bin/caffeinate",
            &["caffeinate", "./train.sh"],
        );
        let a = one(
            &t,
            7001,
            None,
            "caffeinate asserting on behalf of './train.sh' (pid 7000)",
        );
        watchable(&a, "cmd:train.sh", "train.sh");
        assert_eq!(a.subject, 7000);
    }

    #[test]
    fn system_rule_2_daemon_paths_but_not_usr_bin() {
        let mut t = Table::with_shell();
        t.add(40, 1, UID, "/usr/libexec/sharingd", &["sharingd"]);
        t.add(41, ZSH, UID, "/usr/bin/rsync", &["rsync"]);
        assert!(one(&t, 40, None, "").system);
        watchable(&one(&t, 41, None, ""), "cmd:rsync", "rsync");
    }

    #[test]
    fn system_rule_3_installed_apple_apps_are_not_system() {
        let mut t = Table::with_shell();
        t.add(
            42,
            1,
            UID,
            "/Users/u/Applications/Xcode.app/Contents/MacOS/Xcode",
            &["Xcode"],
        );
        t.bundle("/Users/u/Applications/Xcode.app", "com.apple.dt.Xcode");
        t.add(
            43,
            1,
            UID,
            "/Applications/Logic Pro.app/Contents/MacOS/Logic Pro",
            &["Logic Pro"],
        );
        t.bundle("/Applications/Logic Pro.app", "com.apple.logic10");
        watchable(&one(&t, 42, None, ""), "app:com.apple.dt.Xcode", "Xcode");
        watchable(&one(&t, 43, None, ""), "app:com.apple.logic10", "Logic Pro");
    }

    #[test]
    fn a_dead_on_behalf_pid_falls_through_to_the_holder() {
        let mut t = Table::with_shell();
        t.add(
            950,
            ZSH,
            UID,
            "/usr/bin/caffeinate",
            &["caffeinate", "-w", "99999"],
        );
        let a = one(
            &t,
            950,
            Some(99999),
            "caffeinate asserting on behalf of Process ID 99999",
        );
        watchable(&a, "cmd:caffeinate", "caffeinate");
        assert_eq!(a.via, Via::Typed);
    }

    #[test]
    fn truncated_utility_details_fall_back_to_the_parents_argv() {
        let mut t = Table::with_shell();
        t.add(960, ZSH, UID, "/usr/bin/make", &["make"]);
        t.add(
            961,
            960,
            UID,
            "/usr/bin/caffeinate",
            &["caffeinate", "make"],
        );
        let details = format!("{UTILITY_PREFIX}{}", "m".repeat(92));
        let a = one(&t, 961, None, &details);
        watchable(&a, "cmd:make", "make");
        assert_eq!(a.via, Via::Parent);
    }

    #[test]
    fn unreadable_argv_uses_the_process_name() {
        let mut t = Table::with_shell();
        t.add(970, ZSH, UID, "/usr/local/bin/sometool", &[]);
        if let Some((_, argv)) = t.procs.get_mut(&970) {
            *argv = None;
        }
        watchable(&one(&t, 970, None, ""), "cmd:sometool", "sometool");
    }

    #[test]
    fn an_unreadable_pid_is_skipped_for_that_poll() {
        let t = Table::with_shell();
        let h = Holder {
            pid: 4040,
            on_behalf_of: None,
            details: None,
        };
        assert_eq!(Attributor::new().poll(&[h], &t, &viewer()), vec![None]);
    }

    #[test]
    fn the_cache_reads_argv_once_per_identity_and_drops_missing_pids() {
        let mut t = Table::with_shell();
        let python = "/usr/bin/python3";
        t.add(980, ZSH, UID, python, &["python3", "train.py"]);
        let h = [Holder {
            pid: 980,
            on_behalf_of: None,
            details: None,
        }];
        let mut at = Attributor::new();
        let mut key = |t: &Table| {
            let a = at.poll(&h, t, &viewer()).remove(0).expect("attributed");
            (a.key.as_str().to_owned(), t.argv_reads.get())
        };
        assert_eq!(key(&t), ("cmd:python3 train.py".to_owned(), 1));
        assert_eq!(key(&t), ("cmd:python3 train.py".to_owned(), 1));

        // The pid is reused by another run of the same executable: a new start time is a new
        // identity, though the path is the same.
        t.add(980, ZSH, UID, python, &["python3", "eval.py"]);
        if let Some((p, _)) = t.procs.get_mut(&980) {
            p.started = Some(SystemTime::UNIX_EPOCH + Duration::from_secs(2000));
        }
        assert_eq!(key(&t), ("cmd:python3 eval.py".to_owned(), 2));

        // An exec keeps the pid and the start time but changes the path.
        if let Some((p, argv)) = t.procs.get_mut(&980) {
            p.path = Some(PathBuf::from("/usr/bin/tar"));
            *argv = Some(vec!["tar".to_owned()]);
        }
        assert_eq!(key(&t), ("cmd:tar".to_owned(), 3));

        at.poll(&[], &t, &viewer());
        assert!(at.cache.is_empty());
    }

    #[test]
    fn an_app_bundle_is_read_once_for_all_its_processes() {
        let mut t = Table::with_shell();
        let chrome = "/Applications/Google Chrome.app";
        t.bundle(chrome, "com.google.Chrome");
        t.add(
            300,
            1,
            UID,
            &format!("{chrome}/Contents/MacOS/Google Chrome"),
            &["chrome"],
        );
        let helper = format!(
            "{chrome}/Contents/Frameworks/Google Chrome Framework.framework/Helpers/\
             Google Chrome Helper.app/Contents/MacOS/Google Chrome Helper"
        );
        t.add(301, 300, UID, &helper, &["helper"]);
        t.add(302, 1, UID, "/usr/bin/make", &["make"]);
        let holders = [300, 301, 302].map(|pid| Holder {
            pid,
            on_behalf_of: None,
            details: None,
        });
        let mut at = Attributor::new();
        let keys = |a: Vec<Option<Attribution>>| -> Vec<String> {
            a.into_iter()
                .map(|a| a.expect("attributed").key.as_str().to_owned())
                .collect()
        };
        let first = keys(at.poll(&holders, &t, &viewer()));
        assert_eq!(
            first,
            ["app:com.google.Chrome", "app:com.google.Chrome", "cmd:make"]
        );
        assert_eq!(t.app_reads.get(), 1, "one read for Chrome and its helper");
        // A new process of a known app reuses the bundle; one gone from every poll is dropped.
        t.add(303, 300, UID, &helper, &["helper"]);
        let next = keys(at.poll(&holders[1..], &t, &viewer()));
        assert_eq!(next, ["app:com.google.Chrome", "cmd:make"]);
        at.poll(
            &[Holder {
                pid: 303,
                on_behalf_of: None,
                details: None,
            }],
            &t,
            &viewer(),
        );
        assert_eq!(t.app_reads.get(), 1);
        at.poll(&[], &t, &viewer());
        assert!(at.apps.is_empty());
    }

    #[test]
    fn argv_is_read_only_when_a_name_needs_it() {
        let mut t = Table::with_shell();
        t.add(
            990,
            1,
            UID,
            "/Applications/Zoom.app/Contents/MacOS/zoom",
            &["zoom"],
        )
        .bundle("/Applications/Zoom.app", "us.zoom.xos");
        t.add(991, 1, UID, "/usr/bin/make", &["make"]);
        let holders = |pid| Holder {
            pid,
            on_behalf_of: None,
            details: None,
        };
        let mut at = Attributor::new();
        at.poll(&[holders(990)], &t, &viewer());
        assert_eq!(t.argv_reads.get(), 0, "an app is named by its bundle");
        let a = at.poll(&[holders(991), holders(991)], &t, &viewer());
        assert_eq!(a[0].as_ref().map(|a| a.key.as_str()), Some("cmd:make"));
        assert_eq!(t.argv_reads.get(), 1, "once per identity");
    }

    #[test]
    fn a_live_on_behalf_pid_is_the_subject_even_when_the_holder_cannot_be_read() {
        let mut t = Table::with_shell();
        t.add(6001, ZSH, UID, "/usr/bin/make", &["make"]);
        let a = one(&t, 4040, Some(6001), "");
        watchable(&a, "cmd:make", "make");
        assert_eq!((a.via, a.subject), (Via::OnBehalfOf, 6001));
    }

    #[test]
    fn system_rule_3_an_apple_app_below_an_app_folder_is_system() {
        let mut t = Table::with_shell();
        for (pid, app) in [
            (44, "/Applications/Apple Tools/Agent.app"),
            (45, "/Users/u/Applications/Helpers/Agent.app"),
        ] {
            t.add(
                pid,
                1,
                UID,
                &format!("{app}/Contents/MacOS/Agent"),
                &["Agent"],
            );
            t.bundle(app, "com.apple.agent");
            assert!(one(&t, pid, None, "").system, "{app}");
        }
    }

    #[test]
    fn merge_unions_pids_and_kinds_by_key_and_leaves_out_system() {
        let mut t = Table::with_shell();
        t.bundle("/Applications/Google Chrome.app", "com.google.Chrome");
        let helper = "/Applications/Google Chrome.app/Contents/Frameworks/X.app/Contents/MacOS/X";
        t.add(
            10,
            1,
            UID,
            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
            &[],
        );
        t.add(11, 10, UID, helper, &[]);
        t.add(
            90,
            1,
            0,
            "/System/Library/CoreServices/powerd.bundle/powerd",
            &[],
        );
        let hs = [10, 11, 90].map(|pid| Holder {
            pid,
            on_behalf_of: None,
            details: None,
        });
        let attributed = Attributor::new().poll(&hs, &t, &viewer());
        let merged = merge(
            attributed
                .into_iter()
                .flatten()
                .zip(["display", "idle", "idle"]),
        );
        assert_eq!(merged.len(), 1);
        let chrome = &merged[&ProgramKey::app("com.google.Chrome")];
        assert_eq!(chrome.name, "Google Chrome");
        assert_eq!(chrome.pids, BTreeSet::from([10, 11]));
        assert_eq!(chrome.kinds, BTreeSet::from(["display", "idle"]));
    }

    #[test]
    fn program_key_parse_accepts_only_the_persisted_forms() {
        assert_eq!(
            ProgramKey::parse("cmd:claude"),
            Some(ProgramKey::cmd("claude"))
        );
        assert_eq!(
            ProgramKey::parse("app:com.x"),
            Some(ProgramKey::app("com.x"))
        );
        for bad in ["", "cmd:", "app:", "claude", "CMD:claude", "url:x"] {
            assert_eq!(ProgramKey::parse(bad), None, "{bad:?}");
        }
    }

    /// The name of a program run from zsh with `argv`.
    fn name_of(argv: &[&str]) -> String {
        let mut t = Table::with_shell();
        let exe = format!("/opt/bin/{}", basename(argv[0]));
        t.add(5600, ZSH, UID, &exe, argv);
        let a = one(&t, 5600, None, "");
        assert_eq!(a.key.as_str(), format!("cmd:{}", a.name));
        a.name
    }

    #[test]
    fn interpreter_options_name_the_program() {
        let cases: &[(&[&str], &str)] = &[
            (&["python3", "-c", "import x; x.run()"], "python3"),
            (&["python3", "-uc", "print(1)"], "python3"),
            (&["python3", "-m", "pytest", "-x"], "python3 pytest"),
            (&["python3", "-mhttp.server"], "python3 http.server"),
            (&["python3", "-W", "ignore", "train.py"], "python3 train.py"),
            (
                &["python3.13", "-X", "dev", "ml/train.py"],
                "python3.13 train.py",
            ),
            (&["python3", "-"], "python3"),
            (&["node", "-e", "setInterval(() => {}, 1e3)"], "node"),
            (&["node", "--eval=1"], "node"),
            (
                &["node22", "--require", "ts-node/register", "server.js"],
                "node22 server.js",
            ),
            (&["node", "--inspect=9229", "app.js"], "node app.js"),
            (&["ruby3.3", "-I", "lib", "-e", "loop {}"], "ruby3.3"),
            (&["ruby", "-Ilib", "bin/server"], "ruby server"),
            (&["perl", "-e", "sleep 99"], "perl"),
            (&["perl5.30", "-I", "lib", "job.pl"], "perl5.30 job.pl"),
            (
                &["java", "-cp", "lib/*", "com.example.Main"],
                "java com.example.Main",
            ),
            (&["java", "-Xmx2g", "-jar", "build/app.jar"], "java app.jar"),
            (&["osascript", "-e", "delay 99"], "osascript"),
            (
                &["osascript", "-l", "JavaScript", "keep.js"],
                "osascript keep.js",
            ),
            (&["bash", "script.sh"], "bash script.sh"),
            (
                &["/bin/bash", "-e", "./train.sh", "--fast"],
                "bash train.sh",
            ),
            (&["bash", "-o", "pipefail", "run.sh"], "bash run.sh"),
            (&["bash", "--", "run.sh"], "bash run.sh"),
            (&["bash", "-C", "run.sh"], "bash run.sh"),
            (&["fish", "-C", "set x 1", "run.fish"], "fish run.fish"),
            (&["zsh", "-c", "sleep 100"], "zsh"),
            (&["sh", "-ec", "make all"], "sh"),
            (&["-zsh"], "-zsh"),
            (&["pythonista", "x.py"], "pythonista"),
            (&["shasum", "file"], "shasum"),
            (&["make", "-C", "dir"], "make"),
        ];
        for (argv, name) in cases {
            assert_eq!(name_of(argv), *name, "{argv:?}");
        }
    }

    #[test]
    fn caff_is_in_the_caffeinate_family() {
        let mut t = Table::with_shell();
        t.add(6100, ZSH, UID, "/Users/u/.cargo/bin/caff", &["caff"]);
        let a = one(&t, 6100, None, "caff");
        watchable(&a, "cmd:caff", "caff");
        assert_eq!(a.via, Via::Typed);
        // Started by another program, it is that program's, as caffeinate would be.
        t.add(63750, ZSH, UID, "/Users/u/.local/bin/claude", &["claude"]);
        t.add(
            6101,
            63750,
            UID,
            "/Users/u/.cargo/bin/caff",
            &["caff", "-t", "300"],
        );
        let a = one(&t, 6101, None, "caff");
        watchable(&a, "cmd:claude", "claude");
        assert_eq!((a.via, a.subject), (Via::Parent, 63750));
    }

    #[test]
    fn system_rule_2_applies_to_an_app_without_a_bundle_id() {
        let mut t = Table::with_shell();
        let agent = "/System/Library/CoreServices/Agent.app/Contents/MacOS/Agent";
        t.add(60, 1, UID, agent, &["Agent"]);
        let tool = "/Users/u/tools/Tool.app/Contents/MacOS/tool";
        t.add(61, ZSH, UID, tool, &["tool"]);
        assert!(one(&t, 60, None, "").system);
        watchable(&one(&t, 61, None, ""), "cmd:tool", "tool");
    }

    /// The common case, an app's own assertion or a `caffeinate` it started, reads no argv, cold
    /// or warm, and its bundle once.
    #[test]
    fn apps_are_attributed_without_reading_argv() {
        let mut t = Table::with_shell();
        let app = "/Applications/Claude.app";
        t.bundle(app, "com.anthropic.claudefordesktop");
        t.add(
            700,
            1,
            UID,
            &format!("{app}/Contents/MacOS/Claude"),
            &["Claude"],
        );
        t.add(701, 700, UID, "/usr/bin/caffeinate", &["caffeinate", "-i"]);
        let holders = [700, 701].map(|pid| Holder {
            pid,
            on_behalf_of: None,
            details: Some("caffeinate asserting forever"),
        });
        let mut at = Attributor::new();
        for _ in 0..3 {
            let keys: Vec<_> = at
                .poll(&holders, &t, &viewer())
                .into_iter()
                .map(|a| a.expect("attributed").key)
                .collect();
            let claude = ProgramKey::app("com.anthropic.claudefordesktop");
            assert_eq!(keys, [claude.clone(), claude]);
        }
        assert_eq!(t.argv_reads.get(), 0);
        assert_eq!(t.app_reads.get(), 1);
    }

    mod props {
        use super::super::{INTERPRETERS, interpreter};
        use proptest::collection::vec;
        use proptest::prelude::*;

        fn versioned() -> impl Strategy<Value = (usize, String)> {
            (0..INTERPRETERS.len(), "([0-9]{1,2}(\\.[0-9]{1,2})?)?")
                .prop_map(|(i, v)| (i, format!("{}{v}", INTERPRETERS[i].name)))
        }

        proptest! {
            #[test]
            fn versioned_names_match_their_interpreter((i, word) in versioned()) {
                prop_assert_eq!(interpreter(&word).map(|i| i.name), Some(INTERPRETERS[i].name));
            }

            #[test]
            fn inline_code_is_never_the_program(
                (i, _) in versioned(),
                code in "\\PC*",
                rest in vec("\\PC*", 0..3),
            ) {
                for opt in INTERPRETERS[i].code {
                    let mut args = vec![(*opt).to_owned(), code.clone()];
                    args.extend(rest.iter().cloned());
                    prop_assert_eq!(INTERPRETERS[i].script(&args), None);
                }
            }

            #[test]
            fn option_values_are_skipped(
                (i, _) in versioned(),
                value in "\\PC*",
                script in "[a-z][a-z0-9_.]{0,12}",
            ) {
                let interp = &INTERPRETERS[i];
                for opt in interp.value {
                    let args = [(*opt).to_owned(), value.clone(), script.clone()];
                    prop_assert_eq!(interp.script(&args), Some(script.as_str()));
                }
                for opt in interp.program {
                    let args = [(*opt).to_owned(), script.clone(), value.clone()];
                    prop_assert_eq!(interp.script(&args), Some(script.as_str()));
                }
            }

            #[test]
            fn any_argv_is_read_without_panicking(
                (i, _) in versioned(),
                args in vec("-?\\PC{0,6}", 0..6),
            ) {
                let _ = INTERPRETERS[i].script(&args);
            }
        }
    }
}
