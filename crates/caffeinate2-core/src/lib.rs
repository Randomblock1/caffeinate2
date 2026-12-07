//! The domain code `caff` and the menu bar app share: `WHEN` durations, attribution of power
//! assertions to programs, the settings file, the login item, the `caff` context and the status
//! snapshot. Internal: no API stability; use the `libcaff` crate.

#[doc(hidden)]
pub mod attribution;
#[doc(hidden)]
pub mod context;
#[doc(hidden)]
pub mod duration;
#[doc(hidden)]
pub mod login_item;
#[doc(hidden)]
pub mod sessions;
#[doc(hidden)]
pub mod settings;
#[doc(hidden)]
pub mod status;
#[doc(hidden)]
pub mod watch;
