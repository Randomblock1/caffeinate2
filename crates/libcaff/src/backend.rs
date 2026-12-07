//! The internal `trait Backend` over the IOKit calls and the clocks the release rule reads: the
//! one test seam of the library. The real implementation is in `sys.rs`; unit tests use a fake
//! that records every call and can fail on call k.

use std::time::{Duration, SystemTime};

use crate::assertion::Prop;
use crate::error::IoReturn;

/// What `IOPMAssertionCopyProperties` says about an id: its creator and creation time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Owner {
    /// `AssertPID`.
    pub(crate) pid: Option<i32>,
    /// `AssertStartWhen` (a `CFDate`).
    pub(crate) started: Option<SystemTime>,
}

/// The assertion calls, each returning IOKit's `IOReturn`.
pub(crate) trait Backend {
    /// `IOPMAssertionCreateWithProperties` with a dictionary holding exactly `properties`.
    fn create(&self, properties: &[(&'static str, Prop<'_>)]) -> Result<u32, IoReturn>;
    /// `IOPMAssertionSetProperty(id, "AssertionOnBehalfOfPID", CFNumber(pid))`.
    fn set_on_behalf_of(&self, id: u32, pid: i32) -> IoReturn;
    /// `IOPMAssertionRelease(id)`.
    fn release(&self, id: u32) -> IoReturn;
    /// `IOPMAssertionCopyProperties(id)`, decoded; `None` when no assertion has the id.
    fn owner(&self, id: u32) -> Option<Owner>;
    /// The continuous clock (`CLOCK_MONOTONIC_RAW`: counts sleep, never steps).
    fn now(&self) -> Duration;
    /// The wall clock, comparable with `AssertStartWhen`.
    fn wall(&self) -> SystemTime;
    /// This process's pid.
    fn pid(&self) -> i32;
}
