//! `caffeinate2_sys::system`: the system reads shared by `caff`, the tray and the helper. The value
//! types and the reads live in separate files so that the pure users of the types (the helper's
//! `step`, the tray reducer) do not wait for the reads.

mod platform;
mod read;
mod types;

pub use self::{platform::*, read::*, types::*};
