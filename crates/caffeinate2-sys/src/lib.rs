//! The POSIX and Darwin FFI of the caffeinate2 executables, one file per area, with the system
//! reads (`system`), the run-time instance and its paths (`paths`) and the panic hook (`process`)
//! that every binary shares. Internal: no API stability; use the `libcaff` crate.
//!
//! Only the FFI files may contain unsafe code, each opting in at its top and listed in
//! `crates/unsafe-allowlist.txt`; everything else calls their safe wrappers. Nothing here imports
//! the crates above it.

#[doc(hidden)]
pub mod clock;
#[doc(hidden)]
pub mod dropin;
#[doc(hidden)]
pub mod fs;
#[doc(hidden)]
pub mod install;
#[doc(hidden)]
pub mod iokit;
#[doc(hidden)]
pub mod kind;
#[doc(hidden)]
pub mod kqueue;
#[doc(hidden)]
pub mod log;
#[doc(hidden)]
pub mod notify;
#[doc(hidden)]
pub mod paths;
#[doc(hidden)]
pub mod proc;
#[doc(hidden)]
pub mod process;
#[doc(hidden)]
pub mod sha256;
#[doc(hidden)]
pub mod signal;
#[doc(hidden)]
pub mod signpost;
#[doc(hidden)]
pub mod socket;
#[doc(hidden)]
pub mod spawn;
#[doc(hidden)]
pub mod spi;
#[doc(hidden)]
pub mod sysctl;
#[doc(hidden)]
pub mod system;
#[doc(hidden)]
pub mod user;
