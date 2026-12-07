#![doc = include_str!("../README.md")]
#![deny(missing_docs)]
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::print_stdout,
    clippy::print_stderr
)]

#[cfg(not(target_os = "macos"))]
compile_error!(
    "the `libcaff` crate supports macOS only. Declare it under \
     [target.'cfg(target_os = \"macos\")'.dependencies]; for cross-platform \
     keep-awake use the `keepawake` crate."
);

mod assertion;
mod backend;
mod cf;
mod error;
mod process;
mod root_domain;
mod snapshot;
mod sys;

pub use self::assertion::{Assertion, Builder, Holds, Kind};
pub use self::error::{Error, ErrorKind, IoReturn};
pub use self::process::{AppBundle, ProcessInfo};
pub use self::root_domain::{RootDomain, sleep_disabled};
pub use self::snapshot::{AssertionInfo, snapshot};

#[cfg(feature = "__bench")]
#[doc(hidden)]
pub use self::snapshot::bench as __bench;
