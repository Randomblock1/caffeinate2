//! `caffeinate2_ipc::client`: what `caff` and the tray call. The public files below are
//! re-exported here, so callers write `client::Connection`, `client::HoldOptions` and
//! `client::install`; names exported by sibling files must not collide.

mod connection;
mod query;
mod session;
mod setup;
mod types;

pub use self::session::GREETING_TIMEOUT;
pub use self::{connection::*, query::*, setup::*, types::*};
