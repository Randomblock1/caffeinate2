//! The drop-in `caffeinate2`, compatible with `/usr/bin/caffeinate`: pure parsing and assertion
//! planning, Apple's fork-based runtime, and the extras on top (`-e` through the helper,
//! `--drop-root`, units on `-t`).

pub mod drop_root;
pub mod lid_closed;
pub mod parse;
pub mod plan;
pub mod run;
