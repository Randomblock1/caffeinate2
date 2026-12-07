//! `caffeinate2_helper::daemon`: the pure state machine `step`, composed of the hold registry,
//! the ownership machine and the lid-sleep controller, and the event loop that runs its effects.
//! Each file below is re-exported here, so callers write `daemon::step`, `daemon::Config` and
//! `daemon::main`; names exported by sibling files must not collide.

mod event_loop;
mod lid;
mod limits;
mod logging;
#[cfg(test)]
mod model;
mod ownership;
mod peer;
mod platform;
mod record;
mod registry;
mod step;

#[expect(
    unused_imports,
    unreachable_pub,
    reason = "the files other than `event_loop`, `platform` and `step` export only `pub(super)` \
              items, so their globs warn"
)]
pub use self::{
    event_loop::*, lid::*, limits::*, logging::*, ownership::*, peer::*, platform::*, record::*,
    registry::*, step::*,
};
