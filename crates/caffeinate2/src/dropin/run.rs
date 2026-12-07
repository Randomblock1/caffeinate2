//! The drop-in runtime: mode N (exit timer on Apple's uptime clock, pid watch, the `-e` hold) and
//! mode U (Apple's fork model: the launched pid execs the utility, the forked child holds the
//! assertions and the `-e` hold), every exit status and stderr path. FFI goes through
//! `caffeinate2_sys::dropin`; the space `/usr/bin/caffeinate` accepts is checked against it by
//! `tests/differential.rs`.
//!
//! With `-e` and a utility the fork model stays: the holder connects to the helper after the
//! fork, in a fresh process forked from a single-threaded one, where starting the client's thread
//! and socket is as safe as in any process. The launched pid waits for the holder's go-ahead
//! (`Gate`) before it execs, so a helper that is missing or refuses stops the run (exit 1) before
//! the utility starts, as in caff. A `posix_spawn` model would make the drop-in the utility's
//! parent instead, and then it would have to relay its exit status, signals and job control,
//! which the fork model gets from the kernel.

use std::ffi::{OsString, c_int};
use std::fmt::Write as _;
use std::os::unix::process::parent_id;
use std::sync::Arc;
use std::time::Duration;

use libcaff::Builder;

use super::drop_root::{self, DropTo, Ids, Target};
use super::lid_closed::{self, ENDED, HELPER, LidHold, Start as HoldStart};
use super::parse::{DropInParse, DropInPlan, parse_dropin};
use super::plan::{Spec, assertion_specs, on_behalf_of};
use caffeinate2_sys::dropin::{ExecArgs, ExecEnv, Gate};
use caffeinate2_sys::kqueue::{Events, Filter, Kqueue, TimerClock};
use caffeinate2_sys::{log, user};

/// The exit timer's kqueue ident.
const TIMER: usize = 1;

/// What [`main`] leaves to the binary.
#[derive(Debug)]
pub enum Start {
    /// The run is over: exit with this status.
    Exit(c_int),
    /// Mode U: fork and exec `utility` (`caffeinate2_sys::dropin::launch_utility`, whose
    /// `# Safety` the binary's `main` proves), with [`prepare_exec`] in the launched pid and
    /// [`hold_for_utility`] as the holder.
    Launch {
        /// The utility's `argv`, ready for `execvp`.
        utility: ExecArgs,
        /// What both processes need.
        launch: Launch,
    },
}

/// The parsed command line, and the user `--drop-root` runs the utility as.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Launch {
    pub plan: DropInPlan,
    pub drop_to: Option<DropTo>,
}

impl Launch {
    /// Whether the launched pid waits for the holder before the exec: when it takes the `-e`
    /// hold, which can be refused.
    #[must_use]
    pub const fn gated(&self) -> bool {
        self.plan.lid_closed.is_some() && !self.plan.dry_run
    }
}

/// The drop-in's run for `argv` (with `argv[0]`): a parse exit, or all of mode N, ends in
/// [`Start::Exit`]; a utility gives [`Start::Launch`].
///
/// # Safety-usable invariant
///
/// When it returns [`Start::Launch`], it has only parsed `argv` (`parse_dropin`,
/// `ExecArgs::new`) and read the environment and this process's ids (`--drop-root`): it has
/// started no thread, made no CoreFoundation or IOKit call, and stored no file descriptor
/// anywhere.
///
/// # Panics
///
/// In mode N, if no kqueue can be created: that does not happen in the `caffeinate2` binary,
/// which has every fd free.
#[must_use]
pub fn main(argv: &[OsString]) -> Start {
    let plan = match parse_dropin(argv) {
        DropInParse::Exit {
            code,
            stdout,
            stderr,
        } => {
            // Write errors are ignored.
            let _ = log::write_stdout(&stdout);
            log::write_stderr(&stderr);
            return Start::Exit(code);
        }
        DropInParse::Run(plan) => plan,
    };
    let Some(utility) = plan.utility.as_deref().and_then(ExecArgs::new) else {
        return Start::Exit(hold_until_done(&plan));
    };
    let drop_to = if plan.drop_root {
        let sudo = ["SUDO_UID", "SUDO_GID", "SUDO_USER"].map(std::env::var_os);
        let ids = Ids {
            euid: user::euid(),
            uid: user::uid(),
            gid: user::gid(),
            sudo_uid: sudo[0].as_deref(),
            sudo_gid: sudo[1].as_deref(),
            sudo_user: sudo[2].as_deref(),
        };
        match drop_root::target(&ids) {
            Target::Drop(to) => Some(to),
            Target::Nothing(warning) => {
                log::write_stderr(warning.as_bytes());
                None
            }
            Target::Refuse(message) => {
                log::write_stderr(message.as_bytes());
                return Start::Exit(1);
            }
        }
    } else {
        None
    };
    Start::Launch {
        utility,
        launch: Launch { plan, drop_to },
    }
}

/// Mode U, in the launched pid after the holder's go-ahead: `--drop-root`'s switch, else
/// nothing. Returns the utility's environment, or the status to exit with.
///
/// # Errors
/// 126 when the switch failed (its message is on stderr).
pub fn prepare_exec(launch: &Launch) -> Result<ExecEnv, c_int> {
    match &launch.drop_to {
        Some(to) => drop_root::switch(to),
        None => Ok(ExecEnv::Inherit),
    }
}

/// `-v`: what the run holds (or, with `--dry-run`, would hold), one line each, on stderr.
fn say_held(plan: &DropInPlan, specs: &[Spec]) {
    if !plan.verbose {
        return;
    }
    let verb = if plan.dry_run {
        "would hold"
    } else {
        "holding"
    };
    let mut text = String::new();
    for spec in specs {
        let kind = spec.kind.iokit_type();
        if spec.timeout > 0.0 {
            let _ = writeln!(text, "caffeinate2: {verb} {kind} for {} s", spec.timeout);
        } else {
            let _ = writeln!(text, "caffeinate2: {verb} {kind}");
        }
    }
    if let Some(limits) = plan.lid_closed {
        let _ = writeln!(text, "caffeinate2: {verb} {}", lid_closed::describe(limits));
    }
    log::write_stderr(text.as_bytes());
}

/// Mode N: register the timer and the pid watch, take the `-e` hold, create the assertions,
/// then wait for the first event. Exit 0 when the time is up or the watched process exits,
/// 3 when the `-e` hold ends early.
fn hold_until_done(plan: &DropInPlan) -> c_int {
    let events = Arc::new(new_kqueue());
    let mut due = false;
    if plan.timeout != 0 {
        // A value the kernel refuses (beyond ~292 years) means no timer: forever.
        let after = Duration::from_secs(plan.timeout);
        let _ = events.set_timer_on(TIMER, Some(after), TimerClock::Uptime);
    }
    // A process that is gone (or never was) ends the run at once, as in Apple's tool.
    if plan.waitforpid != 0 && events.watch_exit(plan.waitforpid, 0).is_err() {
        due = true;
    }
    let mut hold = None;
    if let Some(limits) = plan.lid_closed.filter(|_| !plan.dry_run && !due) {
        let name = lid_closed::hold_name(None, plan.waitforpid);
        let opts = lid_closed::hold_options(limits, plan.timeout, on_behalf_of(plan), name);
        let mut h = match LidHold::ask(&events, opts) {
            Ok(h) => h,
            Err(status) => return status,
        };
        match h.first(&events) {
            Ok(HoldStart::RunOver) => return 0,
            Ok(HoldStart::Held { reached }) => due |= reached,
            Err(status) => return status,
        }
        hold = Some(h);
    }
    let specs = assertion_specs(plan, None);
    say_held(plan, &specs);
    if !plan.dry_run && !create(specs, on_behalf_of(plan)) {
        return 1;
    }
    let mut ready = Events::with_capacity(4);
    while !due {
        if events.wait(&mut ready, None).is_err() {
            // Nothing can end the run any more; exit as at the timer.
            return 0;
        }
        for ev in ready.iter() {
            match ev.filter {
                Filter::Timer | Filter::Proc => due = true,
                Filter::User if ev.ident == HELPER => {
                    if let Some(reached) = hold.as_mut().and_then(LidHold::events) {
                        return if reached { 0 } else { ENDED };
                    }
                }
                _ => {}
            }
        }
    }
    0
}

/// Mode U, in the forked holder: watch the parent `ppid`, take the `-e` hold (then answer the
/// launched pid's `gate`), create the assertions, wait for the parent to exit; returns the
/// holder's exit status. A hold that ends early only says so: the utility runs on.
///
/// # Safety-usable invariant
///
/// It calls no framework other than CoreFoundation and IOKit (the `libcaff` library), and the
/// only file descriptors it uses are its own (the kqueue, and the helper client's socket and
/// kqueue, whose thread it starts) and the gate's.
///
/// # Panics
///
/// If no kqueue can be created.
#[must_use]
pub fn hold_for_utility(launch: &Launch, ppid: i32, gate: Gate) -> c_int {
    let plan = &launch.plan;
    let events = Arc::new(new_kqueue());
    let watched = events.watch_exit(ppid, 0).is_ok();
    let mut hold = None;
    if let Some(limits) = plan.lid_closed.filter(|_| launch.gated()) {
        if !watched {
            // The launched pid is gone: nothing to hold for.
            return 0;
        }
        let name = lid_closed::hold_name(plan.utility.as_ref().map(|u| u[0].as_os_str()), 0);
        let opts = lid_closed::hold_options(limits, plan.timeout, Some(ppid), name);
        let started = LidHold::ask(&events, opts).and_then(|mut h| {
            let start = h.first(&events)?;
            Ok((h, start))
        });
        match started {
            Ok((_, HoldStart::RunOver)) => return 0,
            Ok((h, HoldStart::Held { .. })) => hold = Some(h),
            Err(status) => {
                gate.refuse(u8::try_from(status).unwrap_or(1));
                return status;
            }
        }
    }
    gate.open();
    // Apple's `createAssertions` calls `getppid()` again for the Details pid.
    let utility_pid = parent_id().cast_signed();
    let specs = assertion_specs(plan, Some(utility_pid));
    say_held(plan, &specs);
    if !plan.dry_run && !create(specs, None) {
        return 1;
    }
    if !watched {
        return 0;
    }
    let mut ready = Events::with_capacity(4);
    loop {
        if events.wait(&mut ready, None).is_err() {
            return 0;
        }
        for ev in ready.iter() {
            match ev.filter {
                Filter::Proc => return 0,
                Filter::User if ev.ident == HELPER => {
                    if let Some(h) = hold.as_mut() {
                        let _ = h.events();
                    }
                }
                _ => {}
            }
        }
    }
}

fn new_kqueue() -> Kqueue {
    match Kqueue::new() {
        Ok(events) => events,
        Err(error) => panic!("caffeinate2 cannot create a kqueue: {error}"),
    }
}

/// Apple's `createAssertions` loop through `libcaff`: one `acquire` per kind; on
/// failure the failure line and stop. Assertions are never released: they die with the process.
fn create(specs: Vec<Spec>, on_behalf: Option<i32>) -> bool {
    for spec in specs {
        let builder = Builder::new(spec.name)
            .details(spec.details)
            .human_readable_reason(spec.reason, spec.bundle)
            .timeout(spec.timeout);
        let Ok(assertion) = builder.acquire(spec.kind) else {
            let line = format!("Failed to create {} assertion\n", spec.kind.iokit_type());
            log::write_stderr(line.as_bytes());
            return false;
        };
        if let Some(pid) = on_behalf {
            let _ = assertion.set_on_behalf_of(pid);
        }
        std::mem::forget(assertion);
    }
    true
}
