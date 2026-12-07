//! The differential test of the drop-in against `/usr/bin/caffeinate`: same cases with both
//! tools, sampled with `libcaff::snapshot()`, normalised and compared byte for byte. Live,
//! `#[ignore]` (CI `live` job). The utility it launches is the probe (`tests/probe/main.rs`),
//! found with `caffeinate2_test_support::locate`. Test names and case ids are the drop-in's row ids: P- the
//! parse table, A- the assertions a plan creates, X- timeouts, waits and utility timing, S- exit
//! statuses and signals.
//!
//! Each case runs both tools at once, each in a process group of its own, and samples the
//! assertions of every process in each group every 25 ms. After normalisation (pids become roles,
//! the holder's name `tool`, the tool's path `{argv0}`; see `Run::roles` and the `norm_*`
//! functions), the exit status, output, assertion phases, process tree, probe log and holder fds
//! must be equal, and the exit and each phase's start must agree within 300 ms. What is left of a
//! run's group when it ends is killed.
//!
//! A menu bar app's watcher turns test assertions into lid-closed holds, so the harness refuses to
//! run while a `caffeinate2-tray` of this uid runs, unless `CAFFEINATE2_DIFFERENTIAL_WITH_TRAY=1`
//! says the run is deliberate.
//!
//! The drop-in is compatible, not identical: only what Apple's tool accepts and the drop-in keeps
//! the meaning of is compared. Input both reject is compared without the error text. The quirks
//! the drop-in drops (`strtol`'s octal, hex, signs and garbage, `-t`/`-w` wrapping, sticky
//! `errno`, `-u`'s 5 s on later kinds, Mac OS Roman Details) and its extra options are tested
//! in `src/dropin` and `tests/dropin.rs`.

#![allow(
    unsafe_code,
    reason = "kill, killpg and getuid on the runs' own processes"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::io::Read;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use caffeinate2_test_support::{locate, procfd};
use libcaff::{AssertionInfo, ProcessInfo, snapshot};

const APPLE: &str = "/usr/bin/caffeinate";
const OURS: &str = env!("CARGO_BIN_EXE_caffeinate2");
const SAMPLE: Duration = Duration::from_millis(25);
const SETTLE_MS: u64 = 400;
const TOLERANCE_MS: u64 = 300;
const MIN_PHASE_MS: u64 = 100;
const USAGE: &str =
    "usage: caffeinate [-disu] [-t timeout] [-w Process ID] [command arguments...]\n";

#[derive(Debug, Clone, Copy)]
struct Stopwatch(Duration);

impl Stopwatch {
    fn start() -> Stopwatch {
        Stopwatch(caffeinate2_sys::clock::monotonic())
    }

    fn ms(self) -> u64 {
        let elapsed = caffeinate2_sys::clock::monotonic().saturating_sub(self.0);
        u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
    }
}

// ---------- Cases ----------

/// One row: how to run a tool, and what the harness does to the run.
#[derive(Debug, Clone)]
struct Case {
    id: String,
    /// The tool's arguments after `argv[0]`, with `{probe}`, `{log}`, `{tmp}` and `{waited}`
    /// replaced (byte strings, so a utility argument can hold any byte).
    args: Vec<Vec<u8>>,
    /// A `sh -c` script instead, with `{tool}` too.
    script: Option<String>,
    /// Signal the launched pid (or with `group`, its process group) at this time.
    signal: Option<Signal>,
    /// When the run has not ended by itself, `stop_with` is sent here.
    stop_at: u64,
    stop_with: i32,
    /// Read the holder's fds at this time.
    holder_fds_at: Option<u64>,
    /// Sample without pausing and keep every assertion seen (for instants).
    burst: bool,
    /// Input both tools reject: their error text is not compared.
    rejected: bool,
}

#[derive(Debug, Clone, Copy)]
struct Signal {
    at: u64,
    number: i32,
    group: bool,
}

impl Case {
    fn new(id: impl Into<String>, args: &[&str]) -> Case {
        Case {
            id: id.into(),
            args: args.iter().map(|a| a.as_bytes().to_vec()).collect(),
            script: None,
            signal: None,
            stop_at: 8_000,
            stop_with: libc::SIGKILL,
            holder_fds_at: None,
            burst: false,
            rejected: false,
        }
    }

    fn raw(id: impl Into<String>, args: Vec<Vec<u8>>) -> Case {
        Case {
            args,
            ..Case::new(id, &[])
        }
    }

    fn script(id: impl Into<String>, script: &str) -> Case {
        Case {
            script: Some(script.to_owned()),
            ..Case::new(id, &[])
        }
    }

    /// A row that runs until stopped: checked until `at`, then sent SIGTERM.
    fn forever(mut self, at: u64) -> Case {
        self.stop_at = at;
        self.stop_with = libc::SIGTERM;
        self
    }

    fn kill_at(mut self, at: u64, number: i32) -> Case {
        self.stop_at = at;
        self.stop_with = number;
        self
    }

    fn signal(mut self, at: u64, number: i32, group: bool) -> Case {
        self.signal = Some(Signal { at, number, group });
        self
    }

    fn burst(mut self) -> Case {
        self.burst = true;
        self
    }

    fn rejected(mut self) -> Case {
        self.rejected = true;
        self
    }

    fn holder_fds_at(mut self, at: u64) -> Case {
        self.holder_fds_at = Some(at);
        self
    }
}

/// What the harness shares with every case of one test: the probe, a temp dir, a waited pid.
#[derive(Debug)]
struct Env {
    probe: PathBuf,
    tmp: PathBuf,
    waited: Option<i32>,
}

impl Env {
    fn new(test: &str) -> Env {
        refuse_while_a_tray_runs();
        // The first exec of a freshly built, ad-hoc signed binary waits for the system's code
        // checks (up to ~0.5 s measured); one silent run of each keeps that out of the timings.
        for tool in [APPLE, OURS] {
            let _ = Command::new(tool)
                .arg("-h")
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        let _ = Command::new(locate::test_exe("probe")).status();
        let tmp = std::env::temp_dir().join(format!(
            "caffeinate2-differential-{}-{test}",
            std::process::id()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        // Runs start in `tmp` and name the probe `./probe`, so a utility's Details string
        // (127 bytes at most) still ends with its pid.
        std::os::unix::fs::symlink(locate::test_exe("probe"), tmp.join("probe")).unwrap();
        Env {
            probe: PathBuf::from("./probe"),
            tmp,
            waited: None,
        }
    }

    fn fill(&self, text: &[u8], log: &Path, tool: &str) -> Vec<u8> {
        let waited = self.waited.map(|pid| pid.to_string()).unwrap_or_default();
        let mut out = text.to_vec();
        for (key, value) in [
            (&b"{tool}"[..], tool.as_bytes()),
            (b"{probe}", self.probe.as_os_str().as_bytes()),
            (b"{log}", log.as_os_str().as_bytes()),
            (b"{tmp}", self.tmp.as_os_str().as_bytes()),
            (b"{waited}", waited.as_bytes()),
        ] {
            out = replace(&out, key, value);
        }
        out
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.tmp);
    }
}

fn replace(haystack: &[u8], needle: &[u8], with: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(haystack.len());
    let mut rest = haystack;
    while let Some(at) = rest.windows(needle.len()).position(|w| w == needle) {
        out.extend_from_slice(&rest[..at]);
        out.extend_from_slice(with);
        rest = &rest[at + needle.len()..];
    }
    out.extend_from_slice(rest);
    out
}

fn refuse_while_a_tray_runs() {
    // SAFETY:
    // Operation: `getuid()` (getuid(2)). Contract: none; it cannot fail and touches no memory.
    let uid = unsafe { libc::getuid() };
    let found = Command::new("/usr/bin/pgrep")
        .args(["-x", "-U", &uid.to_string(), "caffeinate2-tray"])
        .stdout(Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    let deliberate =
        std::env::var_os("CAFFEINATE2_DIFFERENTIAL_WITH_TRAY").is_some_and(|v| v == "1");
    assert!(
        !found || deliberate,
        "refusing to run: a caffeinate2-tray of this user runs, and its watcher turns test \
         assertions into lid-closed holds (helper.md DS6); quit it first \
         (or set CAFFEINATE2_DIFFERENTIAL_WITH_TRAY=1 to run anyway)"
    );
}

// ---------- One run of one tool ----------

/// What a tool did, normalised; equal for both tools when the drop-in is exact.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Observed {
    status: String,
    stdout: Bytes,
    stderr: Bytes,
    phases: Vec<Vec<String>>,
    tree: BTreeSet<String>,
    after: Vec<String>,
    log: Vec<String>,
    holder_fds: Option<Vec<String>>,
}

/// Output compared byte for byte, shown escaped.
#[derive(Clone, PartialEq, Eq)]
struct Bytes(Vec<u8>);

impl Bytes {
    fn is(&self, text: &str) -> bool {
        self.0 == text.as_bytes()
    }

    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    fn ends_with(&self, text: &str) -> bool {
        self.0.ends_with(text.as_bytes())
    }
}

impl std::fmt::Debug for Bytes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "b\"{}\"", self.0.escape_ascii())
    }
}

#[derive(Debug)]
struct Outcome {
    tool: &'static str,
    observed: Observed,
    exit_ms: u64,
    phase_starts: Vec<u64>,
    /// Every assertion seen, in a `burst` case. Not compared: a sample catches an instant only
    /// sometimes (see `instant`).
    seen: Option<BTreeSet<String>>,
}

#[derive(Debug, Clone)]
struct Member {
    /// Generations below the launched pid; `None` when it was first seen already adopted.
    depth: Option<usize>,
    parent: i32,
    name: String,
}

#[derive(Debug)]
struct Run {
    tool: &'static str,
    child: Child,
    root: i32,
    log: PathBuf,
    stdout: Option<JoinHandle<Vec<u8>>>,
    stderr: Option<JoinHandle<Vec<u8>>>,
    exited: Option<(ExitStatus, u64)>,
    signalled: bool,
    stopped_at: Option<u64>,
    members: BTreeMap<i32, Member>,
    /// The members seen holding an assertion.
    holders: BTreeSet<i32>,
    timeline: Vec<(u64, Vec<AssertionInfo>)>,
    holder_fds: Option<Vec<String>>,
}

impl Run {
    fn start(case: &Case, env: &Env, tool: &'static str) -> Run {
        let name = if tool == APPLE { "apple" } else { "ours" };
        let log = env.tmp.join(format!("{}-{name}.log", sanitize(&case.id)));
        let _ = std::fs::remove_file(&log);
        let mut command = if let Some(script) = &case.script {
            let quoted_tool = shell_quote(tool);
            let script = env.fill(script.as_bytes(), &log, &quoted_tool);
            let mut command = Command::new("/bin/sh");
            command.arg("-c").arg(OsString::from_vec(script));
            command
        } else {
            let mut command = Command::new(tool);
            command.args(
                case.args
                    .iter()
                    .map(|arg| OsString::from_vec(env.fill(arg, &log, tool))),
            );
            command
        };
        command
            .current_dir(&env.tmp)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0);
        let mut child = command.spawn().unwrap();
        let root = i32::try_from(child.id()).unwrap();
        let stdout = child.stdout.take().map(read_all);
        let stderr = child.stderr.take().map(read_all);
        Run {
            tool,
            child,
            root,
            log,
            stdout,
            stderr,
            exited: None,
            signalled: false,
            stopped_at: None,
            members: BTreeMap::new(),
            holders: BTreeSet::new(),
            timeline: Vec::new(),
            holder_fds: None,
        }
    }

    /// Records the processes of the run's group not seen before, with their place in the tree
    /// as it is now (a holder keeps its role after its parent dies and launchd adopts it).
    fn update_members(&mut self) {
        for pid in group_pids(self.root) {
            if pid == self.root || self.members.contains_key(&pid) {
                continue;
            }
            let Some(me) = ProcessInfo::of(pid) else {
                continue;
            };
            let mut depth = None;
            let mut at = me.clone();
            for generation in 1..16 {
                if at.ppid == self.root {
                    depth = Some(generation);
                    break;
                }
                match ProcessInfo::of(at.ppid) {
                    Some(up) if at.ppid > 1 => at = up,
                    _ => break,
                }
            }
            self.members.insert(
                pid,
                Member {
                    depth,
                    parent: me.ppid,
                    name: me.name,
                },
            );
        }
    }

    fn sample(&mut self, all: &[AssertionInfo], now: u64) {
        self.update_members();
        let mine: Vec<AssertionInfo> = all
            .iter()
            .filter(|a| a.pid == self.root || self.members.contains_key(&a.pid))
            .cloned()
            .collect();
        self.holders.extend(
            mine.iter()
                .map(|a| a.pid)
                .filter(|pid| self.members.contains_key(pid)),
        );
        self.timeline.push((now, mine));
    }

    fn drive(&mut self, case: &Case, now: u64) {
        if self.exited.is_none() {
            if let Some(status) = self.child.try_wait().unwrap() {
                self.exited = Some((status, now));
                return;
            }
            if let Some(signal) = case.signal
                && !self.signalled
                && now >= signal.at
            {
                self.signalled = true;
                send(self.root, signal.number, signal.group);
            }
            if self.stopped_at.is_none() && now >= case.stop_at {
                self.stopped_at = Some(now);
                send(self.root, case.stop_with, false);
            }
            if self.stopped_at.is_some_and(|at| now >= at + 5_000) {
                send(self.root, libc::SIGKILL, false);
            }
        }
        if let Some(at) = case.holder_fds_at
            && self.holder_fds.is_none()
            && now >= at
        {
            let holder = self.holders.first().copied();
            self.holder_fds = Some(holder.map_or_else(|| vec!["no holder".into()], open_fds));
        }
    }

    fn finish(mut self, waited: Option<i32>, burst: bool) -> Outcome {
        let (status, exit_ms) = self.exited.expect("the run ended");
        self.update_members();
        let left = group_pids(self.root);
        for (&pid, member) in &mut self.members {
            if let Some(now) = ProcessInfo::of(pid).filter(|_| left.contains(&pid)) {
                member.name = now.name;
            }
        }
        // Nothing of a run may outlive it, or keep its pipes open: the group still exists while
        // any member is left, so `killpg` reaches exactly what is left of this run.
        if !left.is_empty() {
            send(self.root, libc::SIGKILL, true);
        }
        let stdout = self
            .stdout
            .take()
            .map(|h| h.join().unwrap())
            .unwrap_or_default();
        let stderr = self
            .stderr
            .take()
            .map(|h| h.join().unwrap())
            .unwrap_or_default();
        // The tree and the roles are of the members that hold something in a compared phase and
        // of what outlived the run: whether a process that held nothing, or held it for less
        // than a phase, was sampled at all (or only after launchd adopted it) is timing.
        let (_, phases, _) = self.phases(waited);
        let in_phases: BTreeSet<String> = phases
            .iter()
            .flatten()
            .filter_map(|a| a.split(' ').next())
            .map(str::to_owned)
            .collect();
        self.members.retain(|pid, member| {
            left.contains(pid) || in_phases.contains(&depth_name(member.depth))
        });
        let (roles, phases, phase_starts) = self.phases(waited);
        let after: Vec<String> = self
            .members
            .iter()
            .map(|(pid, member)| {
                let alive = left.contains(pid);
                format!(
                    "{} {}",
                    depth_name(member.depth),
                    if alive { "alive" } else { "gone" }
                )
            })
            .collect();
        let seen = burst.then(|| {
            self.timeline
                .iter()
                .flat_map(|(_, set)| set.iter().map(|a| norm_assertion(a, &roles)))
                .collect()
        });
        let tree = self
            .members
            .values()
            .map(|m| {
                format!(
                    "{}:{} parent={}",
                    depth_name(m.depth),
                    norm_name(&m.name),
                    roles
                        .get(&m.parent)
                        .cloned()
                        .unwrap_or_else(|| "other".into())
                )
            })
            .collect();
        let log = std::fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .map(|line| norm_log(line, &roles))
            .collect();
        Outcome {
            tool: self.tool,
            observed: Observed {
                status: status_name(status),
                stdout: norm_output(&stdout, self.tool),
                stderr: norm_output(&stderr, self.tool),
                phases,
                tree,
                after,
                log,
                holder_fds: self.holder_fds,
            },
            exit_ms,
            phase_starts,
            seen,
        }
    }

    /// The roles of the pids, and the timeline as phases under them, with their starts.
    fn phases(&self, waited: Option<i32>) -> (BTreeMap<i32, String>, Vec<Vec<String>>, Vec<u64>) {
        let roles = self.roles(waited);
        let timeline: Vec<(u64, Vec<String>)> = self
            .timeline
            .iter()
            .map(|(at, assertions)| {
                let mut set: Vec<String> = assertions
                    .iter()
                    .map(|a| norm_assertion(a, &roles))
                    .collect();
                set.sort();
                (*at, set)
            })
            .collect();
        let (phases, starts) = phases(&timeline);
        (roles, phases, starts)
    }

    fn roles(&self, waited: Option<i32>) -> BTreeMap<i32, String> {
        let mut roles = BTreeMap::new();
        roles.insert(std::process::id().cast_signed(), "harness".to_owned());
        if let Some(pid) = waited {
            roles.insert(pid, "waited".to_owned());
        }
        for (&pid, member) in &self.members {
            roles.insert(pid, depth_name(member.depth));
        }
        roles.insert(self.root, "launched".to_owned());
        roles
    }
}

fn depth_name(depth: Option<usize>) -> String {
    depth.map_or_else(|| "adopted".to_owned(), |d| format!("d{d}"))
}

/// The pids of process group `pgid` (empty once it has no member).
fn group_pids(pgid: i32) -> BTreeSet<i32> {
    let mut pids = vec![0i32; 1024];
    let size = i32::try_from(std::mem::size_of_val(pids.as_slice())).unwrap();
    // SAFETY:
    // Operation: `proc_listpgrppids(pgrpid, buffer, buffersize)` (libproc.h).
    // Contract: `buffer` must be writable for `buffersize` bytes; the kernel copies out at most
    // that many bytes of `pid_t`s and returns the number of pids (0 or less on failure). It
    // keeps no pointer.
    // Evidence: `pids` is a live, initialized `Vec` of 1024 `i32`s (`pid_t` is `i32`, TYPE
    // FACT), exclusively borrowed through the pointer for the call, and `size` is its byte length.
    let n = unsafe { libc::proc_listpgrppids(pgid, pids.as_mut_ptr().cast(), size) };
    let n = usize::try_from(n).unwrap_or(0).min(pids.len());
    pids[..n].iter().copied().filter(|&pid| pid > 0).collect()
}

fn read_all(mut pipe: impl Read + Send + 'static) -> JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = pipe.read_to_end(&mut bytes);
        bytes
    })
}

fn send(pid: i32, signal: i32, group: bool) {
    if group {
        // SAFETY:
        // Operation: `killpg(pgrp, sig)` (killpg(2)). Contract: none on this process's memory.
        // `pgrp` is the group the harness created for this run (`process_group(0)` makes the
        // launched pid its leader), so no other process group is signalled.
        unsafe { libc::killpg(pid, signal) };
    } else {
        // SAFETY:
        // Operation: `kill(pid, sig)` (kill(2)). Contract: none on this process's memory; `pid`
        // is positive (a run's own process), so no group or broadcast is signalled.
        unsafe { libc::kill(pid, signal) };
    }
}

/// The holder's fds as `fd:type`, kqueues left out (Apple's libdispatch and our runtime each
/// keep one); what is compared is that the inherited fds are closed.
fn open_fds(pid: i32) -> Vec<String> {
    procfd::fds(pid)
        .unwrap_or_default()
        .iter()
        .filter(|fd| fd.proc_fdtype != libc::PROX_FDTYPE_KQUEUE.cast_unsigned())
        .map(|fd| format!("{}:{}", fd.proc_fd, fd.proc_fdtype))
        .collect()
}

fn status_name(status: ExitStatus) -> String {
    match (status.code(), status.signal()) {
        (Some(code), _) => format!("exit {code}"),
        (None, Some(signal)) if status.core_dumped() => format!("signal {signal} (core)"),
        (None, Some(signal)) => format!("signal {signal}"),
        _ => format!("{status:?}"),
    }
}

fn norm_output(bytes: &[u8], tool: &str) -> Bytes {
    Bytes(replace(bytes, tool.as_bytes(), b"{argv0}"))
}

fn norm_name(name: &str) -> &str {
    match name {
        "caffeinate" | "caffeinate2" => "tool",
        probe if probe.starts_with("probe-") => "probe",
        other => other,
    }
}

/// Every run of digits that is a known pid becomes its role.
fn norm_pids(text: &str, roles: &BTreeMap<i32, String>) -> String {
    let mut out = String::new();
    let mut digits = String::new();
    for c in text.chars().chain(std::iter::once('\u{0}')) {
        if c.is_ascii_digit() {
            digits.push(c);
            continue;
        }
        if !digits.is_empty() {
            match digits.parse().ok().and_then(|pid: i32| roles.get(&pid)) {
                Some(role) => out.push_str(role),
                None => out.push_str(&digits),
            }
            digits.clear();
        }
        if c != '\u{0}' {
            out.push(c);
        }
    }
    out
}

fn norm_log(line: &str, roles: &BTreeMap<i32, String>) -> String {
    line.split(' ')
        .map(|word| match word.split_once('=') {
            Some((key @ ("pid" | "ppid" | "pgrp"), pid)) => {
                let role = pid.parse().ok().and_then(|pid: i32| roles.get(&pid));
                format!("{key}={}", role.map_or("other", String::as_str))
            }
            _ => word.to_owned(),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn norm_assertion(a: &AssertionInfo, roles: &BTreeMap<i32, String>) -> String {
    let role = |pid: i32| roles.get(&pid).cloned().unwrap_or_else(|| pid.to_string());
    format!(
        "{who} {kind} name={name:?} details={details:?} reason={reason:?} bundle={bundle:?} \
         process={process:?} on_behalf={on_behalf:?} timeout={timeout:?} action={action:?} \
         active={active}",
        who = role(a.pid),
        kind = a.type_name,
        name = a.name,
        details = a.details.as_deref().map(|d| norm_pids(d, roles)),
        reason = a.human_readable_reason,
        bundle = a.bundle_path,
        process = a.process_name.as_deref().map(norm_name),
        on_behalf = a.on_behalf_of_pid.map(role),
        timeout = a.timeout_seconds,
        action = a.timeout_action,
        active = a.active,
    )
}

/// The timeline as phases: runs of equal assertion sets, the short ones left out.
fn phases(timeline: &[(u64, Vec<String>)]) -> (Vec<Vec<String>>, Vec<u64>) {
    let mut raw: Vec<(Vec<String>, u64, u64)> = Vec::new();
    for (at, set) in timeline {
        match raw.last_mut() {
            Some((last, _, end)) if last == set => *end = *at,
            _ => raw.push((set.clone(), *at, *at)),
        }
    }
    // A phase lasts until the next one starts.
    for i in 1..raw.len() {
        raw[i - 1].2 = raw[i].1;
    }
    let last = raw.len().saturating_sub(1);
    let mut kept: Vec<(Vec<String>, u64)> = Vec::new();
    for (i, (set, start, end)) in raw.into_iter().enumerate() {
        if end - start < MIN_PHASE_MS && i != last {
            continue;
        }
        // How long a tool takes to create its first assertion is the 300 ms tolerance's
        // business (the phase start), not a phase of its own.
        if kept.is_empty() && set.is_empty() {
            continue;
        }
        if kept.last().is_none_or(|(prev, _)| *prev != set) {
            kept.push((set, start));
        }
    }
    kept.into_iter().unzip()
}

fn sanitize(id: &str) -> String {
    id.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect()
}

fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

// ---------- Running both tools and comparing ----------

/// Runs `case` with both tools at once and checks that they did the same thing.
fn compare(case: &Case, env: &Env) -> Outcome {
    let [_, ours] = compare_both(case, env);
    ours
}

fn compare_both(case: &Case, env: &Env) -> [Outcome; 2] {
    let clock = Stopwatch::start();
    let mut runs = [Run::start(case, env, APPLE), Run::start(case, env, OURS)];
    let mut ended_at: Option<u64> = None;
    loop {
        let now = clock.ms();
        let all = snapshot().unwrap_or_default();
        for run in &mut runs {
            run.sample(&all, now);
            run.drive(case, now);
        }
        if ended_at.is_none() && runs.iter().all(|run| run.exited.is_some()) {
            ended_at = Some(now);
        }
        if ended_at.is_some_and(|at| now >= at + SETTLE_MS) {
            break;
        }
        if !case.burst {
            thread::sleep(SAMPLE);
        }
    }
    let [apple, ours] = runs.map(|run| run.finish(env.waited, case.burst));
    let compared = |outcome: &Outcome| {
        let mut observed = outcome.observed.clone();
        if case.rejected {
            observed.stderr = Bytes(Vec::new());
        }
        observed
    };
    assert_eq!(
        compared(&apple),
        compared(&ours),
        "{}: {} (left) and caffeinate2 (right) differ",
        case.id,
        apple.tool
    );
    assert!(
        apple.exit_ms.abs_diff(ours.exit_ms) <= TOLERANCE_MS,
        "{}: exit at {} ms (Apple) and {} ms (ours)",
        case.id,
        apple.exit_ms,
        ours.exit_ms
    );
    for (a, o) in apple.phase_starts.iter().zip(&ours.phase_starts) {
        assert!(
            a.abs_diff(*o) <= TOLERANCE_MS,
            "{}: phase starts {:?} (Apple) and {:?} (ours)",
            case.id,
            apple.phase_starts,
            ours.phase_starts
        );
    }
    eprintln!(
        "{}: equal ({}, exit at {}/{} ms)",
        case.id, ours.observed.status, apple.exit_ms, ours.exit_ms
    );
    [apple, ours]
}

/// Runs a `burst` case until each tool has been seen holding `kind` (at most 20 times): the
/// assertion of an immediate exit lives a few milliseconds, and one snapshot takes about as long.
/// Fails if either tool is never seen holding it; returns our last outcome.
fn instant(case: &Case, env: &Env, kind: &str) -> Outcome {
    let mut seen = [false; 2];
    for _ in 0..20 {
        let outcomes = compare_both(&case.clone().burst(), env);
        for (seen, outcome) in seen.iter_mut().zip(&outcomes) {
            *seen |= saw(outcome, kind);
        }
        let [_, ours] = outcomes;
        if seen == [true; 2] {
            return ours;
        }
    }
    panic!(
        "{}: {kind} seen for an instant: Apple {}, ours {}",
        case.id, seen[0], seen[1]
    );
}

/// The kinds `pmset` names, in Apple's creation order, for a flag string such as `dimsu`.
fn kinds_of(flags: &str) -> Vec<&'static str> {
    let order = [
        ('i', "PreventUserIdleSystemSleep"),
        ('d', "PreventUserIdleDisplaySleep"),
        ('s', "PreventSystemSleep"),
        ('u', "UserIsActive"),
        ('m', "PreventDiskIdle"),
    ];
    let kinds: Vec<_> = order
        .iter()
        .filter(|(f, _)| flags.contains(*f))
        .map(|&(_, k)| k)
        .collect();
    if kinds.is_empty() {
        vec!["PreventUserIdleSystemSleep"]
    } else {
        kinds
    }
}

/// The `type timeout` pairs of the one assertion phase, sorted.
fn held(outcome: &Outcome) -> Vec<String> {
    let nonempty: Vec<&Vec<String>> = outcome
        .observed
        .phases
        .iter()
        .filter(|p| !p.is_empty())
        .collect();
    assert_eq!(
        nonempty.len(),
        1,
        "one assertion phase: {:#?}",
        outcome.observed
    );
    let mut pairs: Vec<String> = nonempty[0]
        .iter()
        .map(|a| {
            let kind = a.split(' ').nth(1).unwrap_or_default();
            let timeout = a
                .split(" timeout=")
                .nth(1)
                .and_then(|t| t.split(' ').next())
                .unwrap_or_default();
            format!("{kind} {timeout}")
        })
        .collect();
    pairs.sort();
    pairs
}

fn assert_near(id: &str, what: &str, ms: u64, expected: u64) {
    assert!(
        ms.abs_diff(expected) <= TOLERANCE_MS,
        "{id}: {what} at {ms} ms, expected ~{expected} ms"
    );
}

fn no_assertions(outcome: &Outcome) -> bool {
    outcome.observed.phases.iter().all(Vec::is_empty)
}

// ---------- Rejected input ----------

/// Arguments both tools reject in the parser: bad or missing option values and unknown options.
/// Each exits 1 with nothing on stdout and no assertion. The error text differs (Apple's getopt
/// line and usage; the drop-in's own line and a `--help` hint), so it is checked, not compared.
/// The rows Apple rejects and the drop-in accepts (`-h`, `--help`, `-V`, `-v`, `-e`) and those
/// Apple accepts and the drop-in rejects (`strtol`'s forms) are tested in `dropin::parse`.
#[test]
#[ignore = "live: runs /usr/bin/caffeinate and caffeinate2, creating real power assertions"]
fn p07_to_p35_rows_both_reject() {
    let env = Env::new("parse");
    let rows: &[(&str, &[&[u8]])] = &[
        ("P-07", &[b"-td"]),
        ("P-08", &[b"-t", b"-d"]),
        ("P-09", &[b"-t", b"--"]),
        ("P-16 abc", &[b"-t", b"abc"]),
        ("P-16 empty", &[b"-t", b""]),
        ("P-16 spaces", &[b"-t", b"  "]),
        ("P-16 dash", &[b"-t", b"-"]),
        ("P-19", &[b"-t", b"99999999999999999999", b"-t", b"0"]),
        ("P-27 abc", &[b"-w", b"abc"]),
        ("P-27 range", &[b"-w", b"-99999999999999999999"]),
        ("P-28", &[b"-x"]),
        ("P-29 foo", &[b"--foo"]),
        ("P-30 colon", &[b"-:"]),
        ("P-31", &[b"-d\xc3\xa9"]),
        ("P-32 t", &[b"-t"]),
        ("P-32 dt", &[b"-dt"]),
        ("P-32 w", &[b"-w"]),
        ("P-34", &[b"-x", b"-h"]),
        ("P-35", &[b"-t", b"abc", b"-x"]),
    ];
    for &(id, args) in rows {
        let case = Case::raw(id, args.iter().map(|a| a.to_vec()).collect()).rejected();
        let [apple, ours] = compare_both(&case, &env);
        assert_eq!(ours.observed.status, "exit 1", "{id} (S-01..S-03)");
        assert!(no_assertions(&ours), "{id}: no assertions on a parse exit");
        assert!(ours.observed.stdout.is_empty(), "{id}: nothing on stdout");
        assert!(
            apple.observed.stderr.ends_with(USAGE),
            "{id}: Apple's usage on stderr"
        );
        let text = &ours.observed.stderr;
        assert!(
            text.0.starts_with(b"caffeinate2: ") && text.ends_with("Try 'caffeinate2 --help'.\n"),
            "{id}: one line and the hint: {text:?}"
        );
        assert_eq!(text.0.split(|&b| b == b'\n').count(), 3, "{id}: {text:?}");
    }
}

// ---------- Flags ----------

fn subsets() -> Vec<String> {
    (0u8..32)
        .map(|bits| {
            "dimsu"
                .chars()
                .enumerate()
                .filter(|(i, _)| bits & (1 << i) != 0)
                .map(|(_, c)| c)
                .collect()
        })
        .collect()
}

/// Every subset of `{d,i,m,s,u}` with no `-t`: a forever row (A-01..A-04, `-u`'s 5 s), checked
/// at 2.5 s, then SIGTERM; `TimeoutActionRelease`, the reason and the bundle path are part of
/// every compared assertion. Subsets with both `u` and `m` are left out: Apple's tool leaks
/// `-u`'s 5 s into the disk assertion (A-02), a dropped quirk tested in `dropin::plan`.
#[test]
#[ignore = "live: runs /usr/bin/caffeinate and caffeinate2, creating real power assertions"]
fn a01_to_a04_flag_subsets_forever() {
    let env = Env::new("flags-forever");
    let same = |flags: &String| !(flags.contains('u') && flags.contains('m'));
    for flags in subsets().into_iter().filter(same) {
        let args: Vec<String> = if flags.is_empty() {
            vec![]
        } else {
            vec![format!("-{flags}")]
        };
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let id = format!("flags -{flags} forever").replace(" - ", " (none) ");
        let outcome = compare(&Case::new(&id, &args).forever(2_500), &env);
        assert_eq!(
            outcome.observed.status, "signal 15",
            "{id}: SIGTERMed at 2.5 s"
        );
        let mut expected: Vec<String> = kinds_of(&flags)
            .iter()
            .map(|kind| {
                let five = *kind == "UserIsActive";
                format!("{kind} {}", if five { "Some(5.0)" } else { "None" })
            })
            .collect();
        expected.sort();
        assert_eq!(held(&outcome), expected, "{id}");
    }
}

/// Every subset with `-t 2`: each assertion has a 2 s timeout and the tool exits 0 at 2 s
/// (X-01 for `-i`).
#[test]
#[ignore = "live: runs /usr/bin/caffeinate and caffeinate2, creating real power assertions"]
fn x01_flag_subsets_t2() {
    let env = Env::new("flags-t2");
    for flags in subsets() {
        let mut args = vec!["-t".to_owned(), "2".to_owned()];
        if !flags.is_empty() {
            args.insert(0, format!("-{flags}"));
        }
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let id = format!("flags -{flags} -t 2").replace(" - ", " (none) ");
        let outcome = compare(&Case::new(&id, &args), &env);
        assert_eq!(outcome.observed.status, "exit 0", "{id}");
        assert!(outcome.observed.stderr.is_empty(), "{id}: silent");
        assert_near(&id, "exit", outcome.exit_ms, 2_000);
        let mut expected: Vec<String> = kinds_of(&flags)
            .iter()
            .map(|kind| format!("{kind} Some(2.0)"))
            .collect();
        expected.sort();
        assert_eq!(held(&outcome), expected, "{id}");
    }
}

/// A-05: `-mu -t 3` gives user and disk 3 s, and the tool exits at 3 s.
#[test]
#[ignore = "live: runs /usr/bin/caffeinate and caffeinate2, creating real power assertions"]
fn a05_mu_t3() {
    let env = Env::new("a05");
    let outcome = compare(&Case::new("A-05", &["-mu", "-t", "3"]), &env);
    assert_eq!(outcome.observed.status, "exit 0");
    assert_near("A-05", "exit", outcome.exit_ms, 3_000);
    assert_eq!(
        held(&outcome),
        ["PreventDiskIdle Some(3.0)", "UserIsActive Some(3.0)"]
    );
}

/// X-08: `-u` holds `UserIsActive` for 5 s, then the process stays; killed at 7 s.
#[test]
#[ignore = "live: runs /usr/bin/caffeinate and caffeinate2, creating real power assertions"]
fn x08_u_alone_stays_after_five_seconds() {
    let env = Env::new("x08");
    let outcome = compare(&Case::new("X-08", &["-u"]).forever(7_000), &env);
    assert_eq!(outcome.observed.status, "signal 15");
    assert_eq!(held(&outcome), ["UserIsActive Some(5.0)"]);
    let phases = &outcome.observed.phases;
    assert!(
        phases.last().is_some_and(Vec::is_empty),
        "nothing held after 5 s: {phases:#?}"
    );
    let gone = outcome.phase_starts.get(1).copied().unwrap_or(0);
    assert_near("X-08", "release", gone, 5_000);
}

// ---------- Numbers ----------

/// `-t 2` and `-t2`: 2 s (P-05). `strtol`'s other forms of 2 (`0x2`, `02`, `2abc`, `2.9`, P-10
/// to P-14) are dropped quirks: the drop-in rejects them (`dropin::parse` tests).
#[test]
#[ignore = "live: runs /usr/bin/caffeinate and caffeinate2, creating real power assertions"]
fn p05_two_seconds() {
    let env = Env::new("numbers");
    for args in [&["-t", "2"][..], &["-t2"]] {
        let id = args.join(" ");
        let outcome = compare(&Case::new(&id, args), &env);
        assert_eq!(outcome.observed.status, "exit 0", "{id}");
        assert_near(&id, "exit", outcome.exit_ms, 2_000);
        assert_eq!(
            held(&outcome),
            ["PreventUserIdleSystemSleep Some(2.0)"],
            "{id}"
        );
    }
}

/// X-06: `-t 0` runs until killed, with no timeout. (P-13's `-t 08`, octal garbage read as 0, is
/// a dropped quirk: the drop-in rejects the leading zero.)
#[test]
#[ignore = "live: runs /usr/bin/caffeinate and caffeinate2, creating real power assertions"]
fn x06_t0_runs_forever() {
    let env = Env::new("forever");
    let outcome = compare(&Case::new("X-06 -t 0", &["-t", "0"]).forever(2_500), &env);
    assert_eq!(outcome.observed.status, "signal 15");
    assert_eq!(held(&outcome), ["PreventUserIdleSystemSleep None"]);
}

/// Whether a `burst` case saw the launched pid hold an assertion of `kind`, however briefly.
fn saw(outcome: &Outcome, kind: &str) -> bool {
    let prefix = format!("launched {kind} ");
    outcome
        .seen
        .as_ref()
        .is_some_and(|seen| seen.iter().any(|a| a.starts_with(&prefix)))
}

// ---------- -w ----------

fn waited(script: &str) -> Child {
    Command::new("/bin/sh")
        .args(["-c", script])
        .spawn()
        .unwrap()
}

/// X-03: a pid that does not exist ends the run at once, exit 0, silent. (`-w -1` is a dropped
/// quirk: the drop-in rejects a negative pid.)
#[test]
#[ignore = "live: runs /usr/bin/caffeinate and caffeinate2, creating real power assertions"]
fn x03_w_dead_pid_exits_at_once() {
    let mut env = Env::new("x03");
    let mut dead = waited("exit 0");
    dead.wait().unwrap();
    env.waited = Some(i32::try_from(dead.id()).unwrap());
    let case = Case::new("X-03 dead pid", &["-w", "{waited}"]);
    let outcome = instant(&case, &env, "PreventUserIdleSystemSleep");
    assert_eq!(outcome.observed.status, "exit 0");
    assert!(
        outcome.exit_ms <= TOLERANCE_MS,
        "X-03: at {} ms",
        outcome.exit_ms
    );
    assert!(outcome.observed.stderr.is_empty());
}

/// X-04: `-w <pid exiting 3 at 1 s>` exits 0 when it exits, with on-behalf-of set.
#[test]
#[ignore = "live: runs /usr/bin/caffeinate and caffeinate2, creating real power assertions"]
fn x04_w_live_pid_exiting_3() {
    let mut env = Env::new("x04");
    let mut target = waited("sleep 1; exit 3");
    env.waited = Some(i32::try_from(target.id()).unwrap());
    let outcome = compare(&Case::new("X-04", &["-w", "{waited}"]), &env);
    assert_eq!(target.wait().unwrap().code(), Some(3));
    assert_eq!(outcome.observed.status, "exit 0");
    assert_near("X-04", "exit", outcome.exit_ms, 1_000);
    let phase = outcome
        .observed
        .phases
        .iter()
        .find(|p| !p.is_empty())
        .unwrap();
    assert!(
        phase[0].contains("on_behalf=Some(\"waited\")"),
        "{phase:#?}"
    );
    assert!(
        phase[0].contains("on behalf of Process ID waited\""),
        "{phase:#?}"
    );
}

/// X-05, `-w 0` (X-06) and `-u -w <live>`. X-09 (`-w 4294967297` truncated to pid 1) is a
/// dropped quirk: the drop-in rejects it.
#[test]
#[ignore = "live: runs /usr/bin/caffeinate and caffeinate2, creating real power assertions"]
fn x05_x06_w_with_live_pids() {
    let mut env = Env::new("w-live");
    let mut target = waited("sleep 30");
    env.waited = Some(i32::try_from(target.id()).unwrap());

    let x05 = compare(&Case::new("X-05", &["-t", "1", "-w", "{waited}"]), &env);
    assert_eq!(x05.observed.status, "exit 0");
    assert_near("X-05", "exit", x05.exit_ms, 1_000);
    let phase = x05.observed.phases.iter().find(|p| !p.is_empty()).unwrap();
    assert!(
        phase[0].contains("Process ID waited for 1 secs"),
        "{phase:#?}"
    );

    let x06 = compare(&Case::new("X-06 -w 0", &["-w", "0"]).forever(2_500), &env);
    assert_eq!(x06.observed.status, "signal 15");

    let user = compare(
        &Case::new("-u -w live", &["-u", "-w", "{waited}"]).forever(2_500),
        &env,
    );
    assert_eq!(user.observed.status, "signal 15");
    assert_eq!(held(&user), ["UserIsActive Some(5.0)"]);

    target.kill().unwrap();
    target.wait().unwrap();
}

// ---------- Utility mode ----------

fn assert_mode_u_tree(outcome: &Outcome, id: &str) {
    // The assertions belong to a child of the launched pid, and Details names it.
    assert_eq!(
        outcome.observed.tree,
        BTreeSet::from(["d1:tool parent=launched".to_owned()]),
        "{id}"
    );
    for phase in &outcome.observed.phases {
        for a in phase {
            assert!(a.starts_with("d1 "), "{id}: held by the holder: {a}");
            assert!(
                a.contains("(pid launched)"),
                "{id}: Details names the launched pid: {a}"
            );
        }
    }
}

/// The utility's exit status (S-11) and the exec failures (S-08, S-09).
#[test]
#[ignore = "live: runs /usr/bin/caffeinate and caffeinate2, creating real power assertions"]
fn s08_s09_s11_utility_exit_statuses() {
    let env = Env::new("utility-status");
    let script = env.tmp.join("no-shebang");
    std::fs::write(&script, "exit 5\n").unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let rows: &[(&str, &[&str], &str, &str)] = &[
        ("true", &["true"], "exit 0", ""),
        ("exit 7", &["sh", "-c", "exit 7"], "exit 7", ""),
        (
            "S-08 missing",
            &["caffeinate2-no-such-command"],
            "exit 127",
            "caffeinate2-no-such-command: No such file or directory\n",
        ),
        (
            "S-09 /etc/hosts",
            &["/etc/hosts"],
            "exit 126",
            "/etc/hosts: Permission denied\n",
        ),
        ("no shebang", &["{tmp}/no-shebang"], "exit 5", ""),
        (
            "S-08 empty",
            &[""],
            "exit 127",
            "No such file or directory\n",
        ),
        (
            "-- -x",
            &["--", "-x"],
            "exit 127",
            "-x: No such file or directory\n",
        ),
    ];
    for &(id, args, status, stderr) in rows {
        let outcome = compare(&Case::new(id, args), &env);
        assert_eq!(outcome.observed.status, status, "{id}");
        assert!(
            outcome.observed.stderr.is(stderr),
            "{id}: {:?}",
            outcome.observed.stderr
        );
        assert!(outcome.observed.stdout.is_empty(), "{id}");
    }
}

/// The probe as the utility: it is the launched pid, its holder is its child, `-w` is ignored,
/// an argument with byte 0xFF arrives unchanged.
#[test]
#[ignore = "live: runs /usr/bin/caffeinate and caffeinate2, creating real power assertions"]
fn utility_probe_is_the_launched_pid() {
    let env = Env::new("utility-probe");
    let probe = Case::raw(
        "probe 0xFF arg",
        vec![
            b"{probe}".to_vec(),
            b"probe".to_vec(),
            b"log={log}".to_vec(),
            b"report".to_vec(),
            b"argv".to_vec(),
            b"sleep=1000".to_vec(),
            b"--".to_vec(),
            b"\xff".to_vec(),
        ],
    );
    let outcome = compare(&probe, &env);
    assert_eq!(outcome.observed.status, "exit 0");
    assert_mode_u_tree(&outcome, "probe");
    let log = &outcome.observed.log;
    assert!(log[0].starts_with("pid=launched ppid=harness"), "{log:#?}");
    assert_eq!(log[1], "argv=ff", "the raw 0xFF argument");
    assert_eq!(held(&outcome), ["PreventUserIdleSystemSleep None"]);

    // `-w` is kept in the plan but unused with a utility (P-41).
    let ignored = compare(
        &Case::new(
            "-w 5 utility",
            &["-w", "5", "{probe}", "probe", "sleep=1000"],
        ),
        &env,
    );
    assert_eq!(ignored.observed.status, "exit 0");
    assert_near("-w 5 utility", "exit", ignored.exit_ms, 1_000);
    assert_mode_u_tree(&ignored, "-w 5 utility");
}

/// X-02: `-t 2` with a 4 s utility: the hold is gone by ~2 s (powerd's timeout), the utility runs
/// on, and the tool exits 0 at 4 s.
#[test]
#[ignore = "live: runs /usr/bin/caffeinate and caffeinate2, creating real power assertions"]
fn x02_t2_with_a_4s_utility() {
    let env = Env::new("x02");
    let outcome = compare(
        &Case::new("X-02", &["-t", "2", "{probe}", "probe", "sleep=4000"]),
        &env,
    );
    assert_eq!(outcome.observed.status, "exit 0");
    assert_near("X-02", "exit", outcome.exit_ms, 4_000);
    assert_mode_u_tree(&outcome, "X-02");
    assert_eq!(held(&outcome), ["PreventUserIdleSystemSleep Some(2.0)"]);
    let released = outcome.phase_starts.get(1).copied().unwrap_or(0);
    assert_near("X-02", "release", released, 2_000);
}

/// A-11: a utility name of 200 bytes is cut to 127 bytes of Details. ASCII only: Apple's tool
/// decodes other bytes as Mac OS Roman, the drop-in as UTF-8 (a dropped quirk, tested in
/// `dropin::plan`).
#[test]
#[ignore = "live: runs /usr/bin/caffeinate and caffeinate2, creating real power assertions"]
fn a11_utility_name_of_200_bytes() {
    let env = Env::new("a11");
    let mut name = b"./p".to_vec();
    name.resize(200, b'x');
    let path = env.tmp.join(std::ffi::OsStr::from_bytes(&name[2..]));
    std::os::unix::fs::symlink(locate::test_exe("probe"), path).unwrap();
    let case = Case::raw(
        "A-11",
        vec![name, b"probe".to_vec(), b"sleep=1000".to_vec()],
    );
    let outcome = compare(&case, &env);
    assert_eq!(outcome.observed.status, "exit 0");
    let phase = outcome
        .observed
        .phases
        .iter()
        .find(|p| !p.is_empty())
        .unwrap();
    let details = phase[0].split("details=Some(\"").nth(1).unwrap();
    let details = details.split('"').next().unwrap();
    assert!(
        details.starts_with("caffeinate asserting on behalf of './pxxx"),
        "{details}"
    );
    // 35 bytes of prefix, then 92 of the name.
    assert_eq!(details.len(), 127, "{details}");
    assert!(details.ends_with('x'), "cut before the pid: {details}");
}

/// `$(<tool> echo hi)` gives `hi`; closed stdout (`>&-`, `| true`) changes nothing.
#[test]
#[ignore = "live: runs /usr/bin/caffeinate and caffeinate2, creating real power assertions"]
fn utility_output_and_closed_stdout() {
    let env = Env::new("stdout");
    let hi = compare(
        &Case::script("$(tool echo hi)", "printf '[%s]' \"$({tool} echo hi)\""),
        &env,
    );
    assert!(hi.observed.stdout.is("[hi]"), "{:?}", hi.observed.stdout);
    assert_eq!(hi.observed.status, "exit 0");
    for (id, script) in [
        (">&-", "exec {tool} -t 2 >&-"),
        ("| true", "{tool} -t 2 | true"),
    ] {
        let outcome = compare(&Case::script(id, script), &env);
        assert_eq!(outcome.observed.status, "exit 0", "{id}");
        assert_near(id, "exit", outcome.exit_ms, 2_000);
        assert!(outcome.observed.stdout.is_empty(), "{id}");
    }
}

// ---------- Signals ----------

/// INT, TERM, HUP, QUIT and USR1 to the launched pid kill it by that signal, in mode N and in
/// mode U (S-07; S-11 for the utility's own death).
#[test]
#[ignore = "live: runs /usr/bin/caffeinate and caffeinate2, creating real power assertions"]
fn s07_signals_to_the_launched_pid() {
    let env = Env::new("signals");
    for (name, number) in [
        ("INT", libc::SIGINT),
        ("TERM", libc::SIGTERM),
        ("HUP", libc::SIGHUP),
        ("QUIT", libc::SIGQUIT),
        ("USR1", libc::SIGUSR1),
    ] {
        let n = compare(
            &Case::new(format!("N {name}"), &["-t", "3"]).signal(1_000, number, false),
            &env,
        );
        assert!(
            n.observed.status.starts_with(&format!("signal {number}")),
            "N {name}"
        );
        assert_near(name, "death", n.exit_ms, 1_000);

        let u = compare(
            &Case::new(format!("U {name}"), &["{probe}", "probe", "sleep=3000"])
                .signal(1_000, number, false),
            &env,
        );
        assert!(
            u.observed.status.starts_with(&format!("signal {number}")),
            "U {name}"
        );
        assert_near(name, "death", u.exit_ms, 1_000);
        assert_eq!(
            u.observed.after,
            ["d1 gone"],
            "U {name}: the holder exits too"
        );
    }
}

/// A probe that kills itself with SIGSEGV gives the same status through both tools.
#[test]
#[ignore = "live: runs /usr/bin/caffeinate and caffeinate2, creating real power assertions"]
fn segv_probe_status() {
    let env = Env::new("segv");
    let outcome = compare(
        &Case::new("SEGV", &["{probe}", "probe", "sleep=500", "kill=SEGV"]),
        &env,
    );
    assert!(
        outcome.observed.status.starts_with("signal 11"),
        "{:?}",
        outcome.observed
    );
}

/// SIGKILL to the launched pid in mode U: the holder exits and its assertions are gone.
#[test]
#[ignore = "live: runs /usr/bin/caffeinate and caffeinate2, creating real power assertions"]
fn sigkill_to_the_launched_pid_in_mode_u() {
    let env = Env::new("sigkill");
    let outcome = compare(
        &Case::new("U KILL", &["{probe}", "probe", "sleep=3000"]).signal(
            1_000,
            libc::SIGKILL,
            false,
        ),
        &env,
    );
    assert_eq!(outcome.observed.status, "signal 9");
    assert_eq!(outcome.observed.after, ["d1 gone"]);
    assert!(outcome.observed.phases.last().is_some_and(Vec::is_empty));
}

/// `killpg(TERM)` with a probe that traps TERM and cleans up for 1 s: the holder dies at once,
/// so the assertions are gone at the first sample; the probe exits after 1 s.
#[test]
#[ignore = "live: runs /usr/bin/caffeinate and caffeinate2, creating real power assertions"]
fn killpg_term_with_a_trapping_probe() {
    let env = Env::new("killpg");
    let case = Case::new(
        "killpg TERM",
        &[
            "{probe}",
            "probe",
            "log={log}",
            "trap=TERM:1000:0",
            "sleep=5000",
        ],
    )
    .signal(1_000, libc::SIGTERM, true);
    let outcome = compare(&case, &env);
    assert_eq!(outcome.observed.status, "exit 0");
    assert_near("killpg", "exit", outcome.exit_ms, 2_000);
    assert_eq!(outcome.observed.log, ["got TERM"]);
    let gone = outcome.phase_starts.get(1).copied().unwrap_or(0);
    assert_near("killpg", "assertions gone", gone, 1_000);
}

/// `killpg(INT)` and `killpg(QUIT)` with a probe that traps the signal and cleans up for 1 s: the
/// holder ignores both, so it holds until the probe exits at ~2 s.
#[test]
#[ignore = "live: runs /usr/bin/caffeinate and caffeinate2, creating real power assertions"]
fn killpg_int_and_quit_leave_the_holder_holding() {
    let env = Env::new("killpg-int-quit");
    for (name, number) in [("INT", libc::SIGINT), ("QUIT", libc::SIGQUIT)] {
        let trap = format!("trap={name}:1000:0");
        let id = format!("killpg {name}");
        let case = Case::new(&id, &["{probe}", "probe", "log={log}", &trap, "sleep=5000"])
            .signal(1_000, number, true);
        let outcome = compare(&case, &env);
        assert_eq!(outcome.observed.status, "exit 0", "{id}");
        assert_near(&id, "exit", outcome.exit_ms, 2_000);
        assert_eq!(outcome.observed.log, [format!("got {name}")], "{id}");
        assert_eq!(held(&outcome), ["PreventUserIdleSystemSleep None"], "{id}");
        let gone = outcome.phase_starts.get(1).copied().unwrap_or(0);
        assert_near(&id, "assertions gone", gone, 2_000);
    }
}

/// The wait-for-all-children probe hangs with both tools: the holder is its child (killed at 3 s).
#[test]
#[ignore = "live: runs /usr/bin/caffeinate and caffeinate2, creating real power assertions"]
fn reap_until_echild_hangs() {
    let env = Env::new("reap");
    let outcome = compare(
        &Case::new("reap", &["{probe}", "probe", "reap"]).kill_at(3_000, libc::SIGKILL),
        &env,
    );
    assert_eq!(outcome.observed.status, "signal 9");
    assert_near("reap", "kill", outcome.exit_ms, 3_000);
}

/// Mode U under a sandbox that denies `proc_pidinfo`: the fork guard needs no process query, so
/// the utility runs as with Apple's tool (no holder of either tool is seen holding an assertion
/// under this profile; the comparison covers that too).
#[test]
#[ignore = "live: runs /usr/bin/caffeinate and caffeinate2, creating real power assertions"]
fn utility_under_a_sandbox_without_pidinfo() {
    let env = Env::new("sandbox");
    let outcome = compare(
        &Case::script(
            "sandbox",
            "exec /usr/bin/sandbox-exec -p '(version 1)(allow default)(deny process-info-pidinfo)' \
             {tool} -t 1 {probe} probe sleep=1000",
        ),
        &env,
    );
    assert_eq!(outcome.observed.status, "exit 0");
    assert_near("sandbox", "exit", outcome.exit_ms, 1_000);
}

// ---------- Inheritance ----------

/// Dispositions and fds pass through to the utility; the holder closes the inherited fds.
#[test]
#[ignore = "live: runs /usr/bin/caffeinate and caffeinate2, creating real power assertions"]
fn t_sig_08_inheritance() {
    let env = Env::new("inherit");
    let report = "{tool} {probe} probe log={log} report";
    let rows = [
        ("plain", format!("exec {report}"), "PIPE=dfl"),
        (
            "trap '' PIPE",
            format!("trap '' PIPE; exec {report}"),
            "PIPE=ign",
        ),
        ("nohup", format!("exec nohup {report}"), "HUP=ign"),
        ("background", format!("{report} & wait"), "INT=ign QUIT=ign"),
    ];
    for (id, script, expected) in rows {
        let outcome = compare(&Case::script(id, &script), &env);
        assert_eq!(outcome.observed.status, "exit 0", "{id}");
        let log = &outcome.observed.log;
        assert_eq!(log.len(), 1, "{id}: {log:#?}");
        assert!(log[0].contains(expected), "{id}: {expected} in {log:#?}");
    }
    let fds = compare(
        &Case::script(
            "fds 3-5",
            "exec 3</dev/null 4</dev/null 5</dev/null; exec {tool} {probe} probe log={log} report sleep=1000",
        )
        .holder_fds_at(500),
        &env,
    );
    let log = &fds.observed.log;
    assert!(
        log[0].contains("fds=0,1,2,3,4,5"),
        "the probe sees fds 3-5: {log:#?}"
    );
    let holder = fds.observed.holder_fds.as_ref().unwrap();
    assert!(
        holder.iter().all(|fd| fd
            .split(':')
            .next()
            .is_some_and(|n| n.parse::<i32>().unwrap() < 3)),
        "the holder closed every inherited fd: {holder:?}"
    );
}

// ---------- The harness itself ----------

/// What is left of a run's group when it ends (here a sleeper launchd adopted, holding the
/// run's stdout open) is killed, so the harness cannot wait for it.
#[test]
#[ignore = "live: runs real processes and reads every power assertion"]
fn harness_kills_what_is_left_of_a_run() {
    let env = Env::new("harness-left");
    let clock = Stopwatch::start();
    let outcome = compare(&Case::script("left", "sleep 30 & sleep 0.5; exit 0"), &env);
    assert!(
        clock.ms() < 10_000,
        "the run ended at once: {} ms",
        clock.ms()
    );
    assert_eq!(outcome.observed.status, "exit 0");
    assert_eq!(
        outcome.observed.tree,
        BTreeSet::from(["d1:sleep parent=launched".to_owned()])
    );
    assert_eq!(outcome.observed.after, ["d1 alive"], "killed only then");
}

#[test]
fn phases_leave_out_the_empty_start_and_short_phases() {
    let a = "launched PreventUserIdleSystemSleep".to_owned();
    let b = "launched UserIsActive".to_owned();
    let timeline = vec![
        (0, vec![]),
        (150, vec![a.clone()]),
        (400, vec![a.clone(), b]),
        (450, vec![a.clone()]),
        (900, vec![]),
        (1_000, vec![]),
    ];
    let (phases, starts) = phases(&timeline);
    assert_eq!(phases, [vec![a], vec![]], "{phases:#?}");
    assert_eq!(starts, [150, 900]);
}

#[test]
fn output_is_compared_as_bytes() {
    assert_ne!(norm_output(b"\xfe\n", OURS), norm_output(b"\xff\n", OURS));
    assert_eq!(
        norm_output(format!("{OURS}: x").as_bytes(), OURS),
        norm_output(format!("{APPLE}: x").as_bytes(), APPLE)
    );
}
