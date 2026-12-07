//! The menu bar app `caffeinate2-tray` as a library for its bin and tests. `core` is the whole
//! behaviour as a pure reducer; `shell` executes its effects without AppKit; `appkit` is the only
//! place with unsafe AppKit code. Internal: no API stability.

#[doc(hidden)]
pub mod appkit;
#[doc(hidden)]
pub mod core;
#[doc(hidden)]
pub mod logging;
#[doc(hidden)]
pub mod shell;
