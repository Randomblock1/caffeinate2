//! Creating assertions: `Kind` with its exact IOKit type strings and legacy aliases, `Builder`,
//! `Assertion`, `Holds`, the pure `properties(&Builder, Kind)` table that every create sends, and
//! the release rule for timed assertions (`Expiry`, `still_ours`).

use std::mem::ManuallyDrop;
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use crate::backend::{Backend, Owner};
use crate::error::{Error, ErrorKind, IoReturn};
use crate::sys::IoKit;

const CREATE: &str = "IOPMAssertionCreateWithProperties";
const SET_PROPERTY: &str = "IOPMAssertionSetProperty";
const RELEASE: &str = "IOPMAssertionRelease";

pub(crate) const ON_BEHALF_OF_KEY: &str = "AssertionOnBehalfOfPID";

/// What an assertion prevents. Each variant maps to exactly one IOKit assertion type string.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Kind {
    /// `PreventUserIdleSystemSleep` (`caffeinate -i`). Prevents idle sleep only: closing the lid,
    /// choosing Sleep, or a critically low battery still sleeps the Mac.
    IdleSystemSleep,
    /// `PreventUserIdleDisplaySleep` (`caffeinate -d`). Keeps the display on; also prevents idle
    /// system sleep.
    IdleDisplaySleep,
    /// `PreventSystemSleep` (`caffeinate -s`). Effective on AC power only; does not survive lid
    /// close. The SDK marks it unsupported, but `powerd` honours it and Apple's caffeinate uses it.
    SystemSleep,
    /// `UserIsActive` (`caffeinate -u`): declares the user active, turning the display on.
    ///
    /// # Private API
    /// The type string is not in the public SDK headers; Apple's caffeinate uses it, always with
    /// a timeout (5 s when `-t` is absent).
    UserActive,
    /// `PreventDiskIdle` (`caffeinate -m`). Prevents the disk from idling.
    DiskIdle,
}

impl Kind {
    /// Every kind, in the order Apple's caffeinate creates them (idle, display, system, user, disk).
    pub const ALL: &'static [Kind] = &[
        Kind::IdleSystemSleep,
        Kind::IdleDisplaySleep,
        Kind::SystemSleep,
        Kind::UserActive,
        Kind::DiskIdle,
    ];

    /// The IOKit assertion type string, e.g. `"PreventUserIdleSystemSleep"`.
    #[must_use]
    pub const fn iokit_type(self) -> &'static str {
        match self {
            Kind::IdleSystemSleep => "PreventUserIdleSystemSleep",
            Kind::IdleDisplaySleep => "PreventUserIdleDisplaySleep",
            Kind::SystemSleep => "PreventSystemSleep",
            Kind::UserActive => "UserIsActive",
            Kind::DiskIdle => "PreventDiskIdle",
        }
    }

    /// Parse an IOKit type string (including the legacy `NoIdleSleepAssertion` and
    /// `NoDisplaySleepAssertion` aliases). Unknown strings return `None`.
    #[must_use]
    pub fn from_iokit_type(s: &str) -> Option<Kind> {
        match s {
            "PreventUserIdleSystemSleep" | "NoIdleSleepAssertion" => Some(Kind::IdleSystemSleep),
            "PreventUserIdleDisplaySleep" | "NoDisplaySleepAssertion" => {
                Some(Kind::IdleDisplaySleep)
            }
            "PreventSystemSleep" => Some(Kind::SystemSleep),
            "UserIsActive" => Some(Kind::UserActive),
            "PreventDiskIdle" => Some(Kind::DiskIdle),
            _ => None,
        }
    }
}

/// One value of an assertion's property dictionary, as it is sent to IOKit.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Prop<'a> {
    /// A `CFString`.
    Str(&'a str),
    /// A `CFNumber` holding a double (`kCFNumberDoubleType`).
    F64(f64),
    /// A `CFNumber` holding an int (`kCFNumberIntType`).
    I32(i32),
}

/// The properties of an assertion, without its kind. One builder can create several kinds.
/// Every assertion is created with `TimeoutAction = TimeoutActionRelease`, as Apple's caffeinate
/// does: when a timeout fires, `powerd` destroys the assertion.
#[must_use]
#[derive(Debug, Clone)]
pub struct Builder {
    name: String,
    details: Option<String>,
    /// The reason and the bundle path, as the text sent.
    reason: Option<(String, String)>,
    timeout_secs: f64,
    on_behalf_of: Option<i32>,
}

impl Builder {
    /// Assertions named `name` (IOKit key `AssertName`, required). Not truncated.
    pub fn new(name: impl Into<String>) -> Builder {
        Builder {
            name: name.into(),
            details: None,
            reason: None,
            timeout_secs: 0.0,
            on_behalf_of: None,
        }
    }

    /// `Details`: free-form context shown by `pmset -g assertions`. Not truncated.
    pub fn details(mut self, details: impl Into<String>) -> Builder {
        self.details = Some(details.into());
        self
    }

    /// `HumanReadableReason` plus `BundlePath` (the SDK's `kIOPMAssertionLocalizationBundlePathKey`
    /// in `IOPMLib.h`). IOKit requires the bundle whenever a reason is given. It names the bundle
    /// holding the reason's localizations, not the creator.
    pub fn human_readable_reason(
        mut self,
        reason: impl Into<String>,
        bundle: impl Into<PathBuf>,
    ) -> Builder {
        let bundle = bundle.into().to_string_lossy().into_owned();
        self.reason = Some((reason.into(), bundle));
        self
    }

    /// `TimeoutSeconds`, sent exactly as given (a `CFNumber` double, no rounding). After it, `powerd`
    /// destroys the assertion even if this process hangs or is stopped. `0.0` means no timeout
    /// (the key is not sent). Negative values are sent unchanged, as `caffeinate -t -1` does. NaN
    /// and infinities are refused when acquiring, with
    /// [`ErrorKind::InvalidTimeout`](crate::ErrorKind::InvalidTimeout).
    pub fn timeout(mut self, seconds: f64) -> Builder {
        self.timeout_secs = seconds;
        self
    }

    /// `AssertionOnBehalfOfPID`: names the process the assertion is really for.
    /// pmset and [`snapshot`](crate::snapshot) show it. `powerd` also suspends the assertion while
    /// that process is suspended. The assertion is NOT released when that process exits. The
    /// value is not authenticated: any process may name any pid, so treat it as a claim, not a
    /// proof.
    ///
    /// # Private API
    /// The key is not in the public SDK headers; Apple's caffeinate sets it for `-w`.
    pub fn on_behalf_of(mut self, pid: i32) -> Builder {
        self.on_behalf_of = Some(pid);
        self
    }

    /// Create one assertion of `kind` with one `IOPMAssertionCreateWithProperties` call.
    ///
    /// # Errors
    /// [`ErrorKind::InvalidTimeout`](crate::ErrorKind::InvalidTimeout) for a NaN or infinite
    /// timeout, before any IOKit call;
    /// [`ErrorKind::BadArgument`](crate::ErrorKind::BadArgument) for a type powerd does not know
    /// or a missing name (observed), otherwise whatever IOKit returns.
    pub fn acquire(&self, kind: Kind) -> Result<Assertion, Error> {
        let (id, expiry) = create(&IoKit, self, kind)?;
        Ok(Assertion { id, kind, expiry })
    }

    /// Create one assertion per kind, in the order given, all or nothing. On the first failure
    /// the ones already taken are released (last first) and that failure is returned.
    /// An empty slice gives an empty [`Holds`].
    ///
    /// # Errors
    /// The first failed creation, as for [`Builder::acquire`].
    pub fn acquire_all(&self, kinds: &[Kind]) -> Result<Holds, Error> {
        let made = create_all(&IoKit, self, kinds)?;
        let assertions = made
            .into_iter()
            .zip(kinds)
            .map(|((id, expiry), &kind)| Assertion { id, kind, expiry })
            .collect();
        Ok(Holds { assertions })
    }
}

/// The most properties one create sends.
const MAX_PROPERTIES: usize = 8;

/// The properties of one create, on the stack, borrowing the builder's strings.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Properties<'a> {
    list: [(&'static str, Prop<'a>); MAX_PROPERTIES],
    len: usize,
}

impl<'a> Properties<'a> {
    fn push(&mut self, key: &'static str, value: Prop<'a>) {
        // `properties` pushes at most `MAX_PROPERTIES`, so nothing is ever dropped here.
        if let Some(slot) = self.list.get_mut(self.len) {
            *slot = (key, value);
            self.len += 1;
        }
    }

    /// The properties, in the order pushed.
    pub(crate) fn as_slice(&self) -> &[(&'static str, Prop<'a>)] {
        &self.list[..self.len]
    }
}

/// The property list one create sends, in this order: `AssertType`, `AssertName`,
/// `TimeoutAction`, then only when set `Details`, `HumanReadableReason`, `BundlePath`,
/// `TimeoutSeconds` and `AssertionOnBehalfOfPID`. `AssertLevel` is never sent.
pub(crate) fn properties(builder: &Builder, kind: Kind) -> Properties<'_> {
    let mut props = Properties {
        list: [("", Prop::I32(0)); MAX_PROPERTIES],
        len: 0,
    };
    props.push("AssertType", Prop::Str(kind.iokit_type()));
    props.push("AssertName", Prop::Str(&builder.name));
    props.push("TimeoutAction", Prop::Str("TimeoutActionRelease"));
    if let Some(details) = &builder.details {
        props.push("Details", Prop::Str(details));
    }
    if let Some((reason, bundle)) = &builder.reason {
        props.push("HumanReadableReason", Prop::Str(reason));
        props.push("BundlePath", Prop::Str(bundle));
    }
    if let Some(t) = builder.sent_timeout() {
        props.push("TimeoutSeconds", Prop::F64(t));
    }
    if let Some(pid) = builder.on_behalf_of {
        props.push(ON_BEHALF_OF_KEY, Prop::I32(pid));
    }
    props
}

impl Builder {
    /// The `TimeoutSeconds` a create sends: `None` for no timeout (0.0, or a NaN or infinity,
    /// which [`check_timeout`] refuses first).
    fn sent_timeout(&self) -> Option<f64> {
        let t = self.timeout_secs;
        (t != 0.0 && t.is_finite()).then_some(t)
    }
}

/// NaN and infinities are refused for every create, before IOKit sees them.
fn check_timeout(builder: &Builder) -> Result<(), Error> {
    if builder.timeout_secs.is_finite() {
        Ok(())
    } else {
        Err(Error::without_code(CREATE, ErrorKind::InvalidTimeout))
    }
}

fn create(
    backend: &impl Backend,
    builder: &Builder,
    kind: Kind,
) -> Result<(u32, Option<Expiry>), Error> {
    check_timeout(builder)?;
    let before = (backend.now(), backend.wall());
    let id = backend
        .create(properties(builder, kind).as_slice())
        .map_err(|code| Error::io_return(CREATE, code))?;
    let expiry = builder.sent_timeout().map(|t| Expiry {
        // A negative timeout is due at once: whatever powerd makes of it, the id is checked.
        deadline: before
            .0
            .saturating_add(Duration::try_from_secs_f64(t).unwrap_or(Duration::ZERO)),
        created_after: before.1,
        created_before: backend.wall(),
    });
    Ok((id, expiry))
}

fn create_all(
    backend: &impl Backend,
    builder: &Builder,
    kinds: &[Kind],
) -> Result<Vec<(u32, Option<Expiry>)>, Error> {
    let mut made = Vec::with_capacity(kinds.len());
    for &kind in kinds {
        match create(backend, builder, kind) {
            Ok(one) => made.push(one),
            Err(e) => {
                for &(id, expiry) in made.iter().rev() {
                    release_checked(backend, id, expiry.as_ref());
                }
                return Err(e);
            }
        }
    }
    Ok(made)
}

/// How close to a timed assertion's deadline its id is no longer trusted without a check: the
/// clocks of this process and of `powerd` are read at slightly different moments.
const GUARD: Duration = Duration::from_secs(1);
/// How far `AssertStartWhen` may sit outside the wall-clock window around our create call.
const SLACK: Duration = Duration::from_secs(1);

/// What a timed assertion needs at release to tell its own id from a reissued one.
///
/// `powerd` destroys a timed assertion when its timeout fires (`TimeoutActionRelease`) and may
/// then hand the same id to a later assertion of this process; `IOPMAssertionRelease` checks only
/// the pid (Apple's `PowerManagement`, `configd/PMAssertions.c`, `doCreate` and
/// `lookupAssertion`). So past its deadline a guard must not release its id blindly.
///
/// The deadline is on the continuous clock (`CLOCK_MONOTONIC_RAW`, which counts sleep), read
/// before the create: whether `powerd` counts its timeouts across sleep or not, its timer cannot
/// have fired before this deadline, so before it the id is certainly still ours and is released
/// with no extra call. From [`GUARD`] before the deadline on, the release first asks
/// `IOPMAssertionCopyProperties` about the id and releases only an assertion of this pid whose
/// `AssertStartWhen` falls inside the wall-clock window around our create call (a reissued one
/// was created at least the timeout later). When in doubt it does not release: the assertion is
/// timed, so at worst `powerd` destroys it when its timeout fires.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Expiry {
    deadline: Duration,
    created_after: SystemTime,
    created_before: SystemTime,
}

/// Whether the assertion `IOPMAssertionCopyProperties` described is the one created in `e`'s
/// window by this process (`me`).
fn still_ours(owner: Option<&Owner>, me: i32, e: &Expiry) -> bool {
    let Some(owner) = owner else {
        return false;
    };
    let Some(started) = owner.started else {
        return false;
    };
    let not_before = e.created_after.checked_sub(SLACK);
    let not_after = e.created_before.checked_add(SLACK);
    owner.pid == Some(me)
        && not_before.is_none_or(|t| started >= t)
        && not_after.is_none_or(|t| started <= t)
}

/// The one release path: by id, unless the assertion is timed, near or past its deadline, and
/// the id no longer names it (see [`Expiry`]); then nothing is released and the answer is
/// success.
fn release_checked(backend: &impl Backend, id: u32, expiry: Option<&Expiry>) -> IoReturn {
    if let Some(e) = expiry
        && backend.now().saturating_add(GUARD) >= e.deadline
        && !still_ours(backend.owner(id).as_ref(), backend.pid(), e)
    {
        return IoReturn::SUCCESS;
    }
    backend.release(id)
}

fn set_on_behalf_of(backend: &impl Backend, id: u32, pid: i32) -> Result<(), Error> {
    match backend.set_on_behalf_of(id, pid) {
        IoReturn::SUCCESS => Ok(()),
        code => Err(Error::io_return(SET_PROPERTY, code)),
    }
}

/// A Release answer of `kIOReturnBadArgument` or `kIOReturnNotFound` means the assertion is
/// already gone (its own timeout destroyed it), which is what release wanted.
fn release_result(code: IoReturn) -> Result<(), Error> {
    match code {
        IoReturn::SUCCESS | IoReturn::BAD_ARGUMENT | IoReturn::NOT_FOUND => Ok(()),
        code => Err(Error::io_return(RELEASE, code)),
    }
}

/// Release every assertion, last first, and return the first failure.
fn release_all(backend: &impl Backend, held: &[(u32, Option<Expiry>)]) -> Result<(), Error> {
    let mut first = Ok(());
    for &(id, expiry) in held.iter().rev() {
        let result = release_result(release_checked(backend, id, expiry.as_ref()));
        if first.is_ok() {
            first = result;
        }
    }
    first
}

/// A held power assertion. Dropping it releases it; [`Assertion::release`] does the same but
/// reports failure. Assertions belong to the creating process and die with it.
///
/// Release is by id, as Apple's caffeinate does. For an assertion with a timeout, `powerd` may
/// destroy it when the timeout fires and hand the same id to a later assertion of this process,
/// so near or past that deadline the release first checks with `IOPMAssertionCopyProperties`
/// that the id still names this assertion (created by this pid at this creation time) and
/// otherwise releases nothing. A guard kept past its own timeout therefore never releases
/// someone else's assertion; an assertion without a timeout keeps its id until released.
#[must_use = "dropping an Assertion releases it immediately"]
#[derive(Debug)]
pub struct Assertion {
    id: u32,
    kind: Kind,
    expiry: Option<Expiry>,
}

impl Assertion {
    /// The IOKit `IOPMAssertionID` (unique only while the assertion lives).
    #[must_use]
    pub fn id(&self) -> u32 {
        self.id
    }

    /// The kind it was created with.
    #[must_use]
    pub fn kind(&self) -> Kind {
        self.kind
    }

    /// Set `AssertionOnBehalfOfPID` (`CFNumber` i32) after creation with `IOPMAssertionSetProperty`,
    /// as Apple's caffeinate does for `-w`. Returns IOKit's answer.
    ///
    /// # Private API
    /// See [`Builder::on_behalf_of`].
    ///
    /// # Errors
    /// Whatever `IOPMAssertionSetProperty` returns other than success.
    pub fn set_on_behalf_of(&self, pid: i32) -> Result<(), Error> {
        set_on_behalf_of(&IoKit, self.id, pid)
    }

    /// Release now (`IOPMAssertionRelease`). An assertion already destroyed by its own timeout
    /// is not an error: IOKit then answers `kIOReturnBadArgument` or `kIOReturnNotFound`,
    /// and both map to `Ok(())`, as does an id that now names another assertion (which is left
    /// alone; see the type docs). Any other failure is returned.
    ///
    /// # Errors
    /// Any other `IOReturn` from `IOPMAssertionRelease`.
    pub fn release(self) -> Result<(), Error> {
        let (id, expiry) = self.into_parts();
        release_result(release_checked(&IoKit, id, expiry.as_ref()))
    }

    /// The id and expiry, without running `Drop` (so without releasing).
    fn into_parts(self) -> (u32, Option<Expiry>) {
        let this = ManuallyDrop::new(self);
        (this.id, this.expiry)
    }
}

impl Drop for Assertion {
    fn drop(&mut self) {
        release_checked(&IoKit, self.id, self.expiry.as_ref());
    }
}

/// Several assertions from [`Builder::acquire_all`], released together (last-acquired first).
#[must_use = "dropping Holds releases every assertion immediately"]
#[derive(Debug)]
pub struct Holds {
    assertions: Vec<Assertion>,
}

impl Holds {
    /// How many assertions are held.
    #[must_use]
    pub fn len(&self) -> usize {
        self.assertions.len()
    }

    /// Whether no assertion is held (from an empty `kinds` slice).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.assertions.is_empty()
    }

    /// The held assertions, in acquisition order.
    #[expect(
        clippy::iter_without_into_iter,
        reason = "`IntoIterator for &Holds` would be more public API for what `iter` already does"
    )]
    pub fn iter(&self) -> std::slice::Iter<'_, Assertion> {
        self.assertions.iter()
    }

    /// Release all (reverse order); returns the first error after attempting every release.
    ///
    /// # Errors
    /// The first failure, as for [`Assertion::release`].
    pub fn release(mut self) -> Result<(), Error> {
        self.release_with(&IoKit)
    }

    /// The one release path of both `release` and `Drop`, so the tested order is the one used.
    fn release_with(&mut self, backend: &impl Backend) -> Result<(), Error> {
        let held: Vec<(u32, Option<Expiry>)> = self
            .assertions
            .drain(..)
            .map(Assertion::into_parts)
            .collect();
        release_all(backend, &held)
    }
}

impl Drop for Holds {
    fn drop(&mut self) {
        let _ = self.release_with(&IoKit);
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::collections::HashMap;

    use super::*;

    #[derive(Debug, Clone, PartialEq)]
    enum Call {
        Create(Vec<(&'static str, Owned)>),
        SetOnBehalfOf(u32, i32),
        Release(u32),
        Owner(u32),
    }

    const ME: i32 = 4242;

    /// Records every call; create number `fail_on` (0-based) answers `fail_code`. The clocks
    /// stand still until a test moves them; `owners` is what `IOPMAssertionCopyProperties` says.
    struct Fake {
        calls: RefCell<Vec<Call>>,
        fail_on: Option<usize>,
        fail_code: IoReturn,
        release_codes: RefCell<Vec<IoReturn>>,
        now: Cell<Duration>,
        wall: Cell<SystemTime>,
        owners: RefCell<HashMap<u32, Owner>>,
    }

    impl Fake {
        fn new() -> Fake {
            Fake::failing(None, IoReturn::SUCCESS)
        }

        fn failing(fail_on: Option<usize>, fail_code: IoReturn) -> Fake {
            Fake {
                calls: RefCell::new(Vec::new()),
                fail_on,
                fail_code,
                release_codes: RefCell::new(Vec::new()),
                now: Cell::new(Duration::from_secs(1000)),
                wall: Cell::new(SystemTime::UNIX_EPOCH + Duration::from_hours(500_000)),
                owners: RefCell::new(HashMap::new()),
            }
        }

        /// Move both clocks forward.
        fn advance(&self, d: Duration) {
            self.now.set(self.now.get() + d);
            self.wall.set(self.wall.get() + d);
        }

        fn calls(&self) -> Vec<Call> {
            self.calls.borrow().clone()
        }
    }

    impl Backend for Fake {
        fn create(&self, properties: &[(&'static str, Prop<'_>)]) -> Result<u32, IoReturn> {
            let mut calls = self.calls.borrow_mut();
            let n = calls
                .iter()
                .filter(|c| matches!(c, Call::Create(_)))
                .count();
            calls.push(Call::Create(owned(properties)));
            if self.fail_on == Some(n) {
                Err(self.fail_code)
            } else {
                Ok(100 + u32::try_from(n).unwrap())
            }
        }

        fn set_on_behalf_of(&self, id: u32, pid: i32) -> IoReturn {
            self.calls.borrow_mut().push(Call::SetOnBehalfOf(id, pid));
            IoReturn::SUCCESS
        }

        fn release(&self, id: u32) -> IoReturn {
            self.calls.borrow_mut().push(Call::Release(id));
            let mut codes = self.release_codes.borrow_mut();
            if codes.is_empty() {
                IoReturn::SUCCESS
            } else {
                codes.remove(0)
            }
        }

        fn owner(&self, id: u32) -> Option<Owner> {
            self.calls.borrow_mut().push(Call::Owner(id));
            self.owners.borrow().get(&id).copied()
        }

        fn now(&self) -> Duration {
            self.now.get()
        }

        fn wall(&self) -> SystemTime {
            self.wall.get()
        }

        fn pid(&self) -> i32 {
            ME
        }
    }

    /// A property value the test keeps after the create's borrow ends.
    #[derive(Debug, Clone, PartialEq)]
    enum Owned {
        Str(String),
        F64(f64),
        I32(i32),
    }

    fn owned(props: &[(&'static str, Prop<'_>)]) -> Vec<(&'static str, Owned)> {
        props
            .iter()
            .map(|&(k, v)| {
                let v = match v {
                    Prop::Str(s) => Owned::Str(s.to_owned()),
                    Prop::F64(n) => Owned::F64(n),
                    Prop::I32(n) => Owned::I32(n),
                };
                (k, v)
            })
            .collect()
    }

    fn props(builder: &Builder, kind: Kind) -> Vec<(&'static str, Owned)> {
        owned(properties(builder, kind).as_slice())
    }

    fn s(v: &str) -> Owned {
        Owned::Str(v.to_owned())
    }

    const APPLE_NAME: &str = "caffeinate command-line tool";
    const APPLE_REASON: &str = "THE CAFFEINATE TOOL IS PREVENTING SLEEP.";
    const APPLE_BUNDLE: &str = "/System/Library/CoreServices/powerd.bundle";

    /// The builder caffeinate2's `caffeinate` drop-in uses.
    fn dropin(details: &str, t: i64) -> Builder {
        #[expect(clippy::cast_precision_loss, reason = "the drop-in's own `t as f64`")]
        let t = t as f64;
        Builder::new(APPLE_NAME)
            .details(details)
            .human_readable_reason(APPLE_REASON, APPLE_BUNDLE)
            .timeout(t)
    }

    /// The dictionary Apple's `createAssertionDescription` (`IOKitUser`
    /// `pwr_mgt.subproj/IOPMAssertions.c`) builds for `IOPMAssertionCreateWithDescription(type, name, details, reason, bundle,
    /// timeout, kIOPMAssertionTimeoutActionRelease)`, written out from that source: `AssertName`,
    /// `AssertType`, `Details`, `HumanReadableReason`, `BundlePath`, `TimeoutSeconds` (a
    /// `kCFNumberDoubleType`) only `if (Timeout)`, and `TimeoutAction`.
    fn apple(type_: &str, details: &str, timeout: Option<f64>) -> Vec<(&'static str, Owned)> {
        let mut d = vec![
            ("AssertName", s(APPLE_NAME)),
            ("AssertType", s(type_)),
            ("Details", s(details)),
            ("HumanReadableReason", s(APPLE_REASON)),
            ("BundlePath", s(APPLE_BUNDLE)),
        ];
        if let Some(t) = timeout {
            d.push(("TimeoutSeconds", Owned::F64(t)));
        }
        d.push(("TimeoutAction", s("TimeoutActionRelease")));
        d
    }

    fn sorted(mut v: Vec<(&'static str, Owned)>) -> Vec<(&'static str, Owned)> {
        v.sort_by_key(|(k, _)| *k);
        v
    }

    #[test]
    fn kind_iokit_type_strings() {
        let expected = [
            (Kind::IdleSystemSleep, "PreventUserIdleSystemSleep"),
            (Kind::IdleDisplaySleep, "PreventUserIdleDisplaySleep"),
            (Kind::SystemSleep, "PreventSystemSleep"),
            (Kind::UserActive, "UserIsActive"),
            (Kind::DiskIdle, "PreventDiskIdle"),
        ];
        assert_eq!(Kind::ALL, expected.map(|(k, _)| k));
        for (kind, s) in expected {
            assert_eq!(kind.iokit_type(), s);
            assert_eq!(Kind::from_iokit_type(s), Some(kind));
        }
        assert_eq!(
            Kind::from_iokit_type("NoIdleSleepAssertion"),
            Some(Kind::IdleSystemSleep)
        );
        assert_eq!(
            Kind::from_iokit_type("NoDisplaySleepAssertion"),
            Some(Kind::IdleDisplaySleep)
        );
        assert_eq!(Kind::from_iokit_type("PreventUserIdleSystemSleep "), None);
        assert_eq!(Kind::from_iokit_type("preventdiskidle"), None);
        assert_eq!(Kind::from_iokit_type(""), None);
    }

    #[test]
    fn l1_properties_table() {
        let full = Builder::new("n")
            .details("d")
            .human_readable_reason("r", "/b.bundle")
            .timeout(3.5)
            .on_behalf_of(42);
        assert_eq!(
            props(&full, Kind::DiskIdle),
            vec![
                ("AssertType", s("PreventDiskIdle")),
                ("AssertName", s("n")),
                ("TimeoutAction", s("TimeoutActionRelease")),
                ("Details", s("d")),
                ("HumanReadableReason", s("r")),
                ("BundlePath", s("/b.bundle")),
                ("TimeoutSeconds", Owned::F64(3.5)),
                ("AssertionOnBehalfOfPID", Owned::I32(42)),
            ]
        );
        assert_eq!(
            props(&Builder::new("only a name"), Kind::IdleSystemSleep),
            vec![
                ("AssertType", s("PreventUserIdleSystemSleep")),
                ("AssertName", s("only a name")),
                ("TimeoutAction", s("TimeoutActionRelease")),
            ]
        );
        let long = "x".repeat(300);
        assert_eq!(
            props(
                &Builder::new(long.clone()).details(long.clone()),
                Kind::UserActive
            )[1..4],
            [
                ("AssertName", Owned::Str(long.clone())),
                ("TimeoutAction", s("TimeoutActionRelease")),
                ("Details", Owned::Str(long)),
            ]
        );
    }

    #[test]
    fn l1_properties_table_apple_dropin_rows() {
        // What the drop-in creates for `-i`, `-dimsu` (user and disk at 5 s), `-mu -t 3`,
        // `-t -1`, `-w 99 -t 4` and a utility `make` with `-t 3`.
        let rows: [(Kind, &str, i64, Option<f64>); 9] = [
            (
                Kind::IdleSystemSleep,
                "caffeinate asserting forever",
                0,
                None,
            ),
            (
                Kind::IdleDisplaySleep,
                "caffeinate asserting forever",
                0,
                None,
            ),
            (Kind::SystemSleep, "caffeinate asserting forever", 0, None),
            (
                Kind::UserActive,
                "caffeinate asserting forever",
                5,
                Some(5.0),
            ),
            (Kind::DiskIdle, "caffeinate asserting forever", 5, Some(5.0)),
            (
                Kind::DiskIdle,
                "caffeinate asserting for 3 secs",
                3,
                Some(3.0),
            ),
            (
                Kind::IdleSystemSleep,
                "caffeinate asserting for -1 secs",
                -1,
                Some(-1.0),
            ),
            (
                Kind::IdleSystemSleep,
                "caffeinate asserting on behalf of Process ID 99 for 4 secs",
                4,
                Some(4.0),
            ),
            (
                Kind::IdleSystemSleep,
                "caffeinate asserting on behalf of 'make' (pid 4242)",
                3,
                Some(3.0),
            ),
        ];
        for (kind, details, t, apple_timeout) in rows {
            let ours = props(&dropin(details, t), kind);
            let type_ = match kind {
                Kind::IdleSystemSleep => "PreventUserIdleSystemSleep",
                Kind::IdleDisplaySleep => "PreventUserIdleDisplaySleep",
                Kind::SystemSleep => "PreventSystemSleep",
                Kind::UserActive => "UserIsActive",
                Kind::DiskIdle => "PreventDiskIdle",
            };
            assert_eq!(
                sorted(ours),
                sorted(apple(type_, details, apple_timeout)),
                "{kind:?} {details:?} t={t}"
            );
        }
    }

    #[test]
    fn l1_dropin_on_behalf_of_is_set_after_creation_as_apple_does() {
        // `caffeinate -w 99`: Apple calls IOPMAssertionSetProperty(id, kIOPMAssertionOnBehalfOfPID,
        // CFNumber(kCFNumberIntType, 99)) after each creation (PowerManagement
        // `caffeinate/caffeinate.c`, `createAssertions`).
        let fake = Fake::new();
        let (id, _) = create(&fake, &dropin("d", 4), Kind::IdleSystemSleep).unwrap();
        set_on_behalf_of(&fake, id, 99).unwrap();
        let calls = fake.calls();
        assert_eq!(calls.len(), 2);
        assert!(
            matches!(&calls[0], Call::Create(p) if !p.iter().any(|(k, _)| *k == "AssertionOnBehalfOfPID"))
        );
        assert_eq!(calls[1], Call::SetOnBehalfOf(100, 99));
    }

    fn timeout_prop(t: f64) -> Option<Owned> {
        let list = props(&Builder::new("n").timeout(t), Kind::DiskIdle);
        assert!(list.contains(&("TimeoutAction", s("TimeoutActionRelease"))));
        list.into_iter()
            .find(|(k, _)| *k == "TimeoutSeconds")
            .map(|(_, v)| v)
    }

    #[test]
    fn l2_timeout_sent_exactly() {
        assert_eq!(timeout_prop(2.9), Some(Owned::F64(2.9)));
        assert_eq!(timeout_prop(1e-9), Some(Owned::F64(1e-9)));
        assert_eq!(timeout_prop(-1.0), Some(Owned::F64(-1.0)));
        assert_eq!(timeout_prop(0.0), None);
        assert_eq!(timeout_prop(-0.0), None);
        assert_eq!(timeout_prop(f64::NAN), None);
        assert_eq!(timeout_prop(f64::INFINITY), None);
    }

    #[test]
    fn l5_release_maps_already_gone_to_ok() {
        assert_eq!(release_result(IoReturn::SUCCESS), Ok(()));
        assert_eq!(release_result(IoReturn::BAD_ARGUMENT), Ok(()));
        assert_eq!(release_result(IoReturn::NOT_FOUND), Ok(()));
        let err = release_result(IoReturn::NOT_PERMITTED).unwrap_err();
        assert_eq!(err.operation(), "IOPMAssertionRelease");
        assert_eq!(err.code(), Some(IoReturn::NOT_PERMITTED));
    }

    #[test]
    fn l6_acquire_all_rolls_back_last_first() {
        let kinds = [
            Kind::IdleSystemSleep,
            Kind::IdleDisplaySleep,
            Kind::SystemSleep,
            Kind::DiskIdle,
        ];
        let fake = Fake::failing(Some(3), IoReturn::BAD_ARGUMENT);
        let err = create_all(&fake, &Builder::new("n"), &kinds).unwrap_err();
        assert_eq!(err.operation(), "IOPMAssertionCreateWithProperties");
        assert_eq!(err.kind(), crate::ErrorKind::BadArgument);
        let calls = fake.calls();
        let tail: Vec<&Call> = calls[4..].iter().collect();
        assert_eq!(
            tail,
            [
                &Call::Release(102),
                &Call::Release(101),
                &Call::Release(100)
            ]
        );
        let types: Vec<Owned> = calls[..4]
            .iter()
            .map(|c| match c {
                Call::Create(p) => p[0].1.clone(),
                other => panic!("expected a create, got {other:?}"),
            })
            .collect();
        assert_eq!(
            types,
            [
                s("PreventUserIdleSystemSleep"),
                s("PreventUserIdleDisplaySleep"),
                s("PreventSystemSleep"),
                s("PreventDiskIdle"),
            ]
        );
    }

    #[test]
    fn l6_acquire_all_first_failure_releases_nothing() {
        let fake = Fake::failing(Some(0), IoReturn::new(1));
        let err = create_all(
            &fake,
            &Builder::new("n"),
            &[Kind::DiskIdle, Kind::UserActive],
        )
        .unwrap_err();
        assert_eq!(err.code(), Some(IoReturn::new(1)));
        assert_eq!(fake.calls().len(), 1);
    }

    #[test]
    fn acquire_all_empty_and_success() {
        let fake = Fake::new();
        assert_eq!(create_all(&fake, &Builder::new("n"), &[]), Ok(vec![]));
        assert_eq!(fake.calls(), []);
        assert_eq!(
            create_all(
                &fake,
                &Builder::new("n"),
                &[Kind::DiskIdle, Kind::UserActive]
            ),
            Ok(vec![(100, None), (101, None)])
        );
    }

    #[test]
    fn holds_release_is_reverse_and_reports_first_error() {
        let fake = Fake::new();
        fake.release_codes
            .borrow_mut()
            .extend([0, 7, 9].map(IoReturn::new));
        let err = release_all(&fake, &[(1, None), (2, None), (3, None)]).unwrap_err();
        assert_eq!(err.code(), Some(IoReturn::new(7)));
        assert_eq!(
            fake.calls(),
            [Call::Release(3), Call::Release(2), Call::Release(1)]
        );
    }

    #[test]
    fn holds_release_path_drains_last_acquired_first() {
        let fake = Fake::new();
        let mut holds = Holds {
            assertions: [
                (1, Kind::IdleSystemSleep),
                (2, Kind::SystemSleep),
                (3, Kind::DiskIdle),
            ]
            .into_iter()
            .map(|(id, kind)| Assertion {
                id,
                kind,
                expiry: None,
            })
            .collect(),
        };
        assert_eq!(holds.release_with(&fake), Ok(()));
        assert_eq!(
            fake.calls(),
            [Call::Release(3), Call::Release(2), Call::Release(1)]
        );
        // Drained: dropping `holds` now makes no IOKit call.
        assert!(holds.is_empty());
    }

    #[test]
    fn nan_and_infinite_timeouts_are_refused_before_iokit() {
        for t in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let fake = Fake::new();
            let builder = Builder::new("n").timeout(t);
            let err = create(&fake, &builder, Kind::DiskIdle).unwrap_err();
            assert_eq!(err.kind(), ErrorKind::InvalidTimeout);
            assert_eq!(err.code(), None);
            assert_eq!(
                err.to_string(),
                "IOPMAssertionCreateWithProperties: timeout is NaN or infinite"
            );
            let err = create_all(&fake, &builder, &[Kind::DiskIdle, Kind::UserActive]);
            assert_eq!(err.unwrap_err().kind(), ErrorKind::InvalidTimeout);
            assert_eq!(fake.calls(), []);
        }
    }

    /// A timed assertion made at the fake's start time: id 100, `secs` timeout.
    fn timed(fake: &Fake, secs: f64) -> (u32, Expiry) {
        let (id, expiry) = create(fake, &Builder::new("n").timeout(secs), Kind::DiskIdle).unwrap();
        fake.calls.borrow_mut().clear();
        (id, expiry.unwrap())
    }

    #[test]
    fn untimed_assertions_release_by_id_without_a_check() {
        let fake = Fake::new();
        let (id, expiry) = create(&fake, &Builder::new("n"), Kind::DiskIdle).unwrap();
        assert_eq!(expiry, None);
        fake.advance(Duration::from_secs(1_000_000));
        assert_eq!(release_checked(&fake, id, None), IoReturn::SUCCESS);
        assert_eq!(fake.calls()[1..], [Call::Release(100)]);
    }

    #[test]
    fn timed_assertion_before_its_deadline_releases_without_a_check() {
        let fake = Fake::new();
        let (id, e) = timed(&fake, 60.0);
        assert_eq!(e.deadline, Duration::from_secs(1060));
        fake.advance(Duration::from_secs(58));
        release_checked(&fake, id, Some(&e));
        assert_eq!(fake.calls(), [Call::Release(100)]);
    }

    #[test]
    fn timed_assertion_near_its_deadline_is_released_only_if_still_ours() {
        let fake = Fake::new();
        let (id, e) = timed(&fake, 60.0);
        let created = fake.wall.get();
        fake.advance(Duration::from_millis(59_500));

        // Still ours: same pid, created inside our window.
        fake.owners.borrow_mut().insert(
            id,
            Owner {
                pid: Some(ME),
                started: Some(created),
            },
        );
        release_checked(&fake, id, Some(&e));
        assert_eq!(fake.calls(), [Call::Owner(100), Call::Release(100)]);
    }

    #[test]
    fn expired_id_reissued_to_a_later_assertion_is_not_released() {
        let fake = Fake::new();
        let (id, e) = timed(&fake, 5.0);
        fake.advance(Duration::from_secs(30));
        // powerd destroyed ours at 5 s and gave the id to a newer assertion of this process.
        fake.owners.borrow_mut().insert(
            id,
            Owner {
                pid: Some(ME),
                started: Some(fake.wall.get() - Duration::from_secs(10)),
            },
        );
        assert_eq!(release_checked(&fake, id, Some(&e)), IoReturn::SUCCESS);
        assert_eq!(fake.calls(), [Call::Owner(100)]);
    }

    #[test]
    fn expired_id_that_is_gone_or_foreign_is_not_released() {
        let fake = Fake::new();
        let (id, e) = timed(&fake, -1.0);
        assert_eq!(
            e.deadline,
            Duration::from_secs(1000),
            "negative: due at once"
        );
        // Gone.
        assert_eq!(release_checked(&fake, id, Some(&e)), IoReturn::SUCCESS);
        // Another process's assertion, or one without the facts to tell.
        let created = Some(fake.wall.get());
        for owner in [
            Owner {
                pid: Some(ME + 1),
                started: created,
            },
            Owner {
                pid: None,
                started: created,
            },
            Owner {
                pid: Some(ME),
                started: None,
            },
        ] {
            fake.owners.borrow_mut().insert(id, owner);
            release_checked(&fake, id, Some(&e));
        }
        assert_eq!(fake.calls(), vec![Call::Owner(100); 4]);
    }

    #[test]
    fn still_ours_allows_a_second_of_clock_slack() {
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_hours(500_000);
        let e = Expiry {
            deadline: Duration::ZERO,
            created_after: t0,
            created_before: t0 + Duration::from_millis(5),
        };
        let at = |started: SystemTime| Owner {
            pid: Some(ME),
            started: Some(started),
        };
        assert!(still_ours(Some(&at(t0 - SLACK)), ME, &e));
        assert!(still_ours(Some(&at(e.created_before + SLACK)), ME, &e));
        assert!(!still_ours(
            Some(&at(t0 - SLACK - Duration::from_millis(1))),
            ME,
            &e
        ));
        assert!(!still_ours(
            Some(&at(e.created_before + SLACK + Duration::from_millis(1))),
            ME,
            &e
        ));
        assert!(!still_ours(None, ME, &e));
    }

    #[test]
    fn rollback_and_holds_use_the_checked_release() {
        let fake = Fake::failing(Some(1), IoReturn::BAD_ARGUMENT);
        // The second create fails after the first's deadline has (artificially) passed.
        let builder = Builder::new("n").timeout(-1.0);
        create_all(&fake, &builder, &[Kind::DiskIdle, Kind::UserActive]).unwrap_err();
        assert_eq!(fake.calls().last(), Some(&Call::Owner(100)));
    }

    #[test]
    fn l10_public_types_are_send_and_sync() {
        fn f<T: Send + Sync>() {}
        f::<Kind>();
        f::<Builder>();
        f::<Assertion>();
        f::<Holds>();
        f::<crate::AssertionInfo>();
        f::<crate::ProcessInfo>();
        f::<crate::AppBundle>();
        f::<crate::Error>();
        f::<crate::ErrorKind>();
        f::<crate::IoReturn>();
    }
}
