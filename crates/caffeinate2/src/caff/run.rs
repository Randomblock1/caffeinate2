//! `caff` run mode: plan to holds through the library `Builder` (with their Details and names),
//! `posix_spawnp` of the command, the single-kqueue event loop, signal forwarding, job-control
//! stops and exit-status rules. FFI goes through `caffeinate2_sys`.

use std::collections::VecDeque;
use std::ffi::{OsStr, c_int};
use std::os::fd::AsFd;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use libcaff::{Assertion, Builder};

use super::lid_closed::{self, Reaction};
use super::messages::{self, Msg};
use super::parse::Plan;
use caffeinate2_core::context::Context;
use caffeinate2_core::duration::{self, When};
use caffeinate2_ipc::client::{self, Connection, Hold, HoldEvent, HoldOptions, Verdict};
use caffeinate2_sys::clock;
use caffeinate2_sys::kqueue::{Events, Filter, Kqueue};
use caffeinate2_sys::signal::{self, Disposition, ignore_signal};
use caffeinate2_sys::spawn::{self, Child};
use caffeinate2_sys::{dropin, log, proc};

/// The assertion name of every caff assertion.
pub const NAME: &str = "caffeinate2";
/// The longest command name shown in Details and the hold name, in bytes.
const NAME_MAX: usize = 48;
/// The signals caff handles in mode U.
const HANDLED: [c_int; 4] = [libc::SIGINT, libc::SIGQUIT, libc::SIGTERM, libc::SIGHUP];

const TIMER: usize = 1;
const HELPER: usize = 2;
/// Mode N's status when Lid-Closed Mode ends early (any `Ended` but the deadline's), at the
/// start or later.
pub const ENDED: c_int = 3;

/// The command's name in Details, the hold name and the time-limit notice: its argv\[0\]
/// basename, lossily UTF-8, cut to 48 bytes at a char boundary.
#[must_use]
pub fn command_name(argv0: &OsStr) -> String {
    let base = Path::new(argv0).file_name().unwrap_or(argv0);
    let name = String::from_utf8_lossy(base.as_bytes());
    let mut end = name.len().min(NAME_MAX);
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    name[..end].to_owned()
}

/// The IOKit `Details` of the run's assertions.
#[must_use]
pub fn details(plan: &Plan) -> String {
    let limit = messages::at_most(plan.when);
    if let Some(cmd) = &plan.command {
        let name = command_name(&cmd[0]);
        return format!("caff: while '{name}' runs{limit}");
    }
    if let Some(pid) = plan.wait {
        return format!("caff: until process {pid} exits{limit}");
    }
    match plan.when {
        Some(w @ When::Duration(_)) => format!("caff: for {w}"),
        Some(w @ When::Deadline(_)) => format!("caff: {w}"),
        None => "caff: until stopped".to_owned(),
    }
}

/// The helper hold's `name`.
#[must_use]
pub fn hold_name(plan: &Plan) -> String {
    match (&plan.command, plan.wait) {
        (Some(cmd), _) => format!("caff: {}", command_name(&cmd[0])),
        (None, Some(pid)) => format!("caff: -w {pid}"),
        (None, None) => "caff".to_owned(),
    }
}

/// `WHEN` as a length fixed now: a duration as is, a clock time resolved in the local zone.
fn length(when: When) -> u64 {
    match when {
        When::Duration(secs) => secs,
        When::Deadline(c) => duration::secs_until_local(c),
    }
}

/// The battery charge for a battery message, read only when one is shown.
fn pct(ctx: Option<&Context>) -> impl FnOnce() -> Option<u8> + '_ {
    move || ctx.and_then(|c| lid_closed::battery_percent(&c.instance))
}

fn say(m: &Msg) {
    log::write_stderr(m.text().as_bytes());
}

/// Every hold of the run; releasing is idempotent.
struct Holds {
    iokit: Vec<Assertion>,
    helper: Option<Hold>,
}

impl Holds {
    fn release(&mut self) {
        // Dropping the last hold releases it and closes the connection.
        self.helper = None;
        while let Some(a) = self.iokit.pop() {
            let _ = a.release();
        }
    }
}

/// The run's state outside the holds.
struct Run<'a> {
    plan: &'a Plan,
    /// Only `-e` uses it.
    ctx: Option<&'a Context>,
    kq: Arc<Kqueue>,
    queue: Arc<Mutex<VecDeque<HoldEvent>>>,
    holds: Holds,
    /// stderr is a tty: notices and the banner are shown.
    tty: bool,
    deadline: Option<Duration>,
    /// `WHEN` elapsed, or the `-w` pid exited: the holds are gone, and mode N ends with 0.
    reached: bool,
    paused: bool,
    floor: u8,
    /// What the helper hold asked for, for the update that adds the command's pid.
    hold_opts: Option<HoldOptions>,
    /// The command's pid once it is spawned.
    child: Option<i32>,
}

impl Run<'_> {
    fn notice(&self, m: &Msg) {
        if self.tty {
            say(m);
        }
    }

    fn next_event(&self) -> Option<HoldEvent> {
        self.queue
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front()
    }

    /// `WHEN` elapsed, or the helper's deadline did: the holds go; a command keeps running (the
    /// time-limit notice, printed once the command runs). Mode N then exits 0, which the caller
    /// does.
    fn reach(&mut self) {
        self.holds.release();
        let _ = self.kq.set_timer(TIMER, None);
        if !std::mem::replace(&mut self.reached, true) && self.child.is_some() {
            self.time_up();
        }
    }

    fn time_up(&self) {
        if let Some(cmd) = &self.plan.command {
            self.notice(&Msg::TimeUp(command_name(&cmd[0])));
        }
    }

    /// The run's first steps for `-e`: the limits, the hold, its first event, the stale-helper
    /// note. `Err(status)` when the run cannot start. Asking does not block: the first event
    /// (`Refused` when the helper says no or does not answer within the client's 5 s) is waited
    /// for here, on the run's kqueue, where the `-w` pid's exit is already watched.
    fn take_helper_hold(&mut self, ctx: &Context) -> Result<(), c_int> {
        let (limits, warnings) = lid_closed::limits(&ctx.user.config);
        warnings.iter().for_each(say);
        let limits = self.plan.limits.apply(limits);
        self.floor = limits.battery_floor.percent_or_zero();
        self.kq.add_user(HELPER).map_err(|e| fail(&e))?;
        let conn = Connection::open(&ctx.instance, client::GREETING_TIMEOUT).map_err(|e| {
            say(&lid_closed::refused(&e, self.floor, pct(Some(ctx))));
            1
        })?;
        // After the connect, which may wait out launchd's restart throttle.
        let left = self.deadline.map(|d| d.saturating_sub(clock::monotonic()));
        let opts = lid_closed::hold_options(limits, left, self.plan.wait, hold_name(self.plan));
        let (kq, queue) = (Arc::clone(&self.kq), Arc::clone(&self.queue));
        let on_event = move |e| {
            queue
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push_back(e);
            let _ = kq.trigger_user(HELPER);
        };
        match conn.acquire(opts.clone(), on_event) {
            Ok(hold) => self.holds.helper = Some(hold),
            Err(e) => {
                say(&lid_closed::refused(&e, self.floor, pct(Some(ctx))));
                return Err(1);
            }
        }
        self.hold_opts = Some(opts);
        let mut events = Events::with_capacity(4);
        let first = loop {
            if let Some(e) = self.next_event() {
                break e;
            }
            self.kq.wait(&mut events, None).map_err(|e| fail(&e))?;
            // The exit is reported once: the hold goes, and mode N ends as it starts.
            if events.iter().any(|ev| ev.filter == Filter::Proc) {
                self.reach();
                return Ok(());
            }
        };
        match lid_closed::react(first, &mut self.paused, self.floor, pct(Some(ctx))) {
            Reaction::Nothing => {}
            Reaction::Notice(m) => self.notice(&m),
            Reaction::Deadline => self.reach(),
            Reaction::Refused(m) => {
                say(&m);
                self.holds.release();
                return Err(1);
            }
            // Ended as soon as it began: as an end during the run, so mode N exits 3 and a
            // command still runs.
            Reaction::Ended(m) => {
                say(&m);
                self.holds.helper = None;
                if self.plan.command.is_none() {
                    self.holds.release();
                    return Err(ENDED);
                }
            }
        }
        if self.tty && client::judge(Ok(&conn.greeting()), client::local_build()) == Verdict::Stale
        {
            self.notice(&Msg::Stale);
        }
        Ok(())
    }

    /// Tags the helper hold with the command's pid, keeping what is left of its deadline.
    fn hold_for(&self, child: i32) {
        if let (Some(hold), Some(opts)) = (&self.holds.helper, &self.hold_opts) {
            // An update restarts the deadline from now.
            let deadline = self.deadline.map(|d| d.saturating_sub(clock::monotonic()));
            let _ = hold.update(HoldOptions {
                deadline,
                on_behalf_of: Some(child),
                ..opts.clone()
            });
        }
    }

    /// Then the IOKit assertions, one at a time so that the failure message can name the failing
    /// type. `secs` is their `TimeoutSeconds`.
    fn take_assertions(&mut self, secs: Option<f64>) -> Result<(), c_int> {
        let kinds = if self.reached {
            Vec::new()
        } else {
            self.plan.kinds.iokit()
        };
        let mut builder = Builder::new(NAME).details(details(self.plan));
        if let Some(secs) = secs {
            builder = builder.timeout(secs);
        }
        if let Some(pid) = self.plan.wait {
            builder = builder.on_behalf_of(pid);
        }
        for kind in kinds {
            match builder.acquire(kind) {
                Ok(a) => self.holds.iokit.push(a),
                Err(e) => {
                    self.holds.release();
                    say(&Msg::AssertionFailed {
                        kind: kind.iokit_type(),
                        code: e.code(),
                    });
                    return Err(1);
                }
            }
        }
        Ok(())
    }

    /// The helper's queued events during the run; `Some(status)` ends mode N.
    fn helper_events(&mut self) -> Option<c_int> {
        while let Some(e) = self.next_event() {
            if self.holds.helper.is_none() {
                continue;
            }
            match lid_closed::react(e, &mut self.paused, self.floor, pct(self.ctx)) {
                Reaction::Nothing => {}
                Reaction::Notice(m) => self.notice(&m),
                Reaction::Deadline => {
                    self.reach();
                    if self.plan.command.is_none() {
                        return Some(0);
                    }
                }
                // A refusal only ever comes first; later it is an end like any other.
                Reaction::Ended(m) | Reaction::Refused(m) => {
                    say(&m);
                    self.holds.helper = None;
                    if self.plan.command.is_none() {
                        self.holds.release();
                        return Some(ENDED);
                    }
                }
            }
        }
        None
    }

    fn arm_timer(&self) -> Result<(), c_int> {
        match self.deadline {
            Some(d) if !self.reached => {
                let left = d.saturating_sub(clock::monotonic());
                self.kq.set_timer(TIMER, Some(left)).map_err(|e| fail(&e))
            }
            _ => Ok(()),
        }
    }

    /// Mode N: until `WHEN`, the `-w` pid's exit, the hold's end, or a signal's default. A
    /// detached session (`ready`) also ends on INT, TERM or HUP, releasing its holds, and says
    /// that it holds through `ready` once everything is taken.
    fn without_command(&mut self, ready: Option<&mut dyn FnMut() -> bool>) -> c_int {
        if self.tty {
            let banner = messages::banner(self.plan.kinds, self.plan.when, self.plan.wait);
            log::write_stderr(banner.as_bytes());
        }
        if self.reached {
            return 0;
        }
        if let Err(status) = self.arm_timer() {
            self.holds.release();
            return status;
        }
        if let Some(ready) = ready {
            for s in HANDLED {
                if self.kq.watch_signal(s).is_ok() {
                    let _ = ignore_signal(s);
                }
            }
            if !ready() {
                self.holds.release();
                return 1;
            }
        }
        let mut events = Events::with_capacity(16);
        loop {
            if let Err(e) = self.kq.wait(&mut events, None) {
                self.holds.release();
                return fail(&e);
            }
            for ev in events.iter() {
                match ev.filter {
                    Filter::Timer => {
                        self.reach();
                        return 0;
                    }
                    Filter::Proc | Filter::Signal => {
                        self.holds.release();
                        return 0;
                    }
                    Filter::User => {
                        if let Some(status) = self.helper_events() {
                            return status;
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    /// Mode U: spawn, then wait for the command whatever happens to the holds.
    fn with_command(&mut self, stdio: &spawn::Stdio) -> c_int {
        let plan = self.plan;
        let Some(argv) = plan.argv() else {
            return 1;
        };
        // SIGCHLD at its default and watched before the spawn, so no exit is missed.
        let _ = signal::set_default(libc::SIGCHLD);
        if let Err(e) = self.kq.watch_signal(libc::SIGCHLD) {
            self.holds.release();
            return fail(&e);
        }
        for s in HANDLED {
            // Inherited as ignored: stays ignored, not forwarded.
            if signal::disposition(s).is_ok_and(|d| d == Disposition::Default)
                && self.kq.watch_signal(s).is_ok()
            {
                let _ = ignore_signal(s);
            }
        }
        let tty = spawn::open_tty();
        // The command gets exactly the fds caff was given: those of 0-2 open at entry and every
        // fd of 3 or more its caller passed (`caff make 3>log`, a make jobserver, `flock`), never
        // one caff opened. What caff switched to `SIG_IGN` (PIPE and the forwarded signals) is
        // `SIG_DFL` again in the command; what caff inherited ignored stays ignored.
        let sigdef = signal::switched_to_ignore();
        let child = match spawn::spawn(&argv, sigdef, &stdio.for_command()) {
            Ok(pid) => pid,
            Err(errno) => {
                self.holds.release();
                let cmd = String::from_utf8_lossy(argv[0].as_bytes()).into_owned();
                if errno == libc::ENOENT {
                    say(&Msg::NotFound { cmd });
                    return 127;
                }
                let line = dropin::perror_line(b"", errno);
                let error = String::from_utf8_lossy(line.strip_suffix(b"\n").unwrap_or(&line));
                say(&Msg::CannotRun {
                    cmd,
                    error: error.into_owned(),
                });
                return 126;
            }
        };
        self.child = Some(child);
        for a in &self.holds.iokit {
            let _ = a.set_on_behalf_of(child);
        }
        self.hold_for(child);
        if self.reached {
            self.time_up();
        }
        let _ = self.arm_timer();
        let mut events = Events::with_capacity(16);
        loop {
            // caff must outlive the command to pass its status on: if the event loop fails, it
            // stops forwarding signals and the timer, and waits for the command directly.
            if let Err(e) = self.kq.wait(&mut events, None) {
                log::write_stderr(
                    format!("caff: {e}; waiting for the command without the event loop\n")
                        .as_bytes(),
                );
                return self.wait_blocking(child);
            }
            for ev in events.iter() {
                match ev.filter {
                    Filter::Signal if ev.ident == libc::SIGCHLD as usize => {
                        if let Some(status) = self.reap(child) {
                            return status;
                        }
                    }
                    Filter::Signal => {
                        let s = c_int::try_from(ev.ident).unwrap_or(0);
                        let interactive = s == libc::SIGINT || s == libc::SIGQUIT;
                        // A terminal's ^C or ^\ already reached the command, which is in
                        // caff's foreground process group.
                        if !(interactive && spawn::in_foreground(tty.as_ref().map(AsFd::as_fd))) {
                            let _ = proc::signal(child, s);
                        }
                    }
                    Filter::Timer => self.reach(),
                    Filter::User => {
                        let _ = self.helper_events();
                    }
                    _ => {}
                }
            }
        }
    }

    /// The command's end without the event loop: a blocking `waitpid` until it exits or dies,
    /// stopping caff with it on a stop.
    fn wait_blocking(&mut self, child: i32) -> c_int {
        loop {
            match spawn::wait_child_blocking(child) {
                Ok(Child::Exited(code)) => {
                    self.holds.release();
                    return code;
                }
                Ok(Child::Signaled(s)) => {
                    self.holds.release();
                    signal::reraise(s);
                }
                Ok(Child::Stopped(s)) => {
                    signal::stop_like(s);
                    let _ = proc::signal(child, libc::SIGCONT);
                }
                Err(e) => {
                    self.holds.release();
                    return fail(&e);
                }
            }
        }
    }

    /// Everything `waitpid` has for the child: its status ends the run, a stop stops caff too.
    fn reap(&mut self, child: i32) -> Option<c_int> {
        loop {
            match spawn::wait_child(child) {
                Ok(None) => return None,
                Ok(Some(Child::Exited(code))) => {
                    self.holds.release();
                    return Some(code);
                }
                Ok(Some(Child::Signaled(s))) => {
                    self.holds.release();
                    signal::reraise(s);
                }
                Ok(Some(Child::Stopped(s))) => {
                    signal::stop_like(s);
                    let _ = proc::signal(child, libc::SIGCONT);
                }
                Err(e) => {
                    self.holds.release();
                    return Some(fail(&e));
                }
            }
        }
    }
}

/// An error outside the catalogue (kqueue, signals): `caff: {error}`, exit 1.
fn fail(e: &std::io::Error) -> c_int {
    log::write_stderr(format!("caff: {e}\n").as_bytes());
    1
}

/// Runs `plan` and returns caff's exit status; a command's death by a
/// signal is re-raised and does not return. `-e` needs `ctx` (the helper instance and the
/// settings file); without it, `-e` prints [`messages::NO_HOME`] and returns 1.
#[must_use]
pub fn run(plan: &Plan, ctx: Option<&Context>) -> c_int {
    run_with(plan, ctx, None)
}

/// [`run`] for a detached session (mode N only): `ready` is called once every hold is taken and
/// says whether the session could record itself; INT, TERM and HUP end the run with 0.
#[must_use]
pub fn run_with(
    plan: &Plan,
    ctx: Option<&Context>,
    ready: Option<&mut dyn FnMut() -> bool>,
) -> c_int {
    let stdio = spawn::reserve_stdio();
    // A message into a closed pipe must not kill caff: mode U ends with the command's status
    // whatever happens to stderr. The command gets `SIG_DFL` back.
    if signal::disposition(libc::SIGPIPE).is_ok_and(|d| d == Disposition::Default) {
        let _ = ignore_signal(libc::SIGPIPE);
    }
    let tty = stdio.open[2] && spawn::is_tty(2) && !plan.quiet;
    let secs = plan.when.map(length);
    let deadline = secs.map(|s| clock::monotonic() + Duration::from_secs(s));
    if let Some(pid) = plan.wait
        && !proc::exists(pid)
    {
        say(&Msg::NoProcess(pid));
        return 1;
    }
    let kq = match Kqueue::new() {
        Ok(kq) => Arc::new(kq),
        Err(e) => return fail(&e),
    };
    let mut run = Run {
        plan,
        ctx,
        kq,
        queue: Arc::default(),
        holds: Holds {
            iokit: Vec::new(),
            helper: None,
        },
        tty,
        deadline,
        reached: false,
        paused: false,
        floor: 0,
        hold_opts: None,
        child: None,
    };
    if plan.kinds.lid_closed && ctx.is_none() {
        log::write_stderr(messages::NO_HOME.as_bytes());
        return 1;
    }
    // Watched before any hold, so an exit while the helper answers is not missed.
    if let Some(pid) = plan.wait
        && let Err(e) = run.kq.watch_exit(pid, 0)
    {
        // Gone since the check: it exited.
        if e.raw_os_error() != Some(libc::ESRCH) {
            return fail(&e);
        }
        run.reached = true;
    }
    #[expect(clippy::cast_precision_loss, reason = "at most 365 days, exact in f64")]
    let mut timeout = secs.map(|s| s as f64);
    if let Some(ctx) = ctx.filter(|_| plan.kinds.lid_closed && !run.reached) {
        if let Err(status) = run.take_helper_hold(ctx) {
            return status;
        }
        // The helper's answer comes out of `WHEN`: `-t 60` still ends 60 s after the start.
        if let Some(d) = run.deadline {
            let left = d.saturating_sub(clock::monotonic());
            if left.is_zero() {
                run.reach();
            }
            timeout = Some(left.as_secs_f64());
        }
    }
    if let Err(status) = run.take_assertions(timeout) {
        return status;
    }
    if plan.command.is_some() {
        run.with_command(stdio)
    } else {
        run.without_command(ready)
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    use super::{command_name, details, hold_name};
    use crate::caff::parse::Plan;
    use caffeinate2_core::duration::{Clock, When};

    fn plan(when: Option<When>, wait: Option<i32>, cmd: Option<&str>) -> Plan {
        Plan {
            when,
            wait,
            command: cmd.map(|c| vec![OsString::from(c), OsString::from("-j8")]),
            ..Plan::default()
        }
    }

    const H2: Option<When> = Some(When::Duration(7200));
    const AT: Option<When> = Some(When::Deadline(Clock {
        hour: 17,
        minute: 30,
    }));

    #[test]
    fn details_and_hold_names_per_situation() {
        let rows = [
            (
                plan(None, None, Some("make")),
                "caff: while 'make' runs",
                "caff: make",
            ),
            (
                plan(H2, None, Some("/usr/bin/make")),
                "caff: while 'make' runs, for at most 2h",
                "caff: make",
            ),
            (
                plan(AT, None, Some("make")),
                "caff: while 'make' runs, until 17:30",
                "caff: make",
            ),
            (
                plan(None, Some(4242), None),
                "caff: until process 4242 exits",
                "caff: -w 4242",
            ),
            (
                plan(H2, Some(4242), None),
                "caff: until process 4242 exits, for at most 2h",
                "caff: -w 4242",
            ),
            (
                plan(AT, Some(4242), None),
                "caff: until process 4242 exits, until 17:30",
                "caff: -w 4242",
            ),
            (
                plan(Some(When::Duration(5400)), None, None),
                "caff: for 1h30m",
                "caff",
            ),
            (plan(AT, None, None), "caff: until 17:30", "caff"),
            (plan(None, None, None), "caff: until stopped", "caff"),
        ];
        for (p, want_details, want_name) in rows {
            assert_eq!(details(&p), want_details);
            assert_eq!(hold_name(&p), want_name);
        }
    }

    #[test]
    fn command_names_are_basenames_cut_to_48_bytes() {
        assert_eq!(command_name("./build.sh".as_ref()), "build.sh");
        assert_eq!(command_name("make".as_ref()), "make");
        let long = "x".repeat(200);
        assert_eq!(command_name(long.as_ref()).len(), 48);
        // 47 ASCII bytes and a two-byte char: cut before the char.
        let edge = format!("{}é", "a".repeat(47));
        assert_eq!(command_name(edge.as_ref()), "a".repeat(47));
        let bytes = OsString::from_vec(b"/x/m\xffke".to_vec());
        assert_eq!(command_name(&bytes), "m\u{fffd}ke");
        let p = plan(None, None, Some(&"y".repeat(300)));
        assert!(details(&p).len() <= 256);
    }
}
