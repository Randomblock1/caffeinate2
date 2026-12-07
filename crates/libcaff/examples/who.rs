//! Example: list what keeps this Mac awake and which app it belongs to.
//! Compiled in CI, never run by `cargo test`.
//!
//! Illustration only: caffeinate2's `attribution` module has the full attribution rules.

use libcaff::{ProcessInfo, snapshot};

fn main() -> Result<(), libcaff::Error> {
    for a in snapshot()?.into_iter().filter(|a| a.active) {
        let pid = a.on_behalf_of_pid.unwrap_or(a.pid);
        let who = ProcessInfo::of(pid);
        let label = match who.as_ref().and_then(ProcessInfo::app_bundle) {
            Some(b) => b.bundle_id.unwrap_or(b.name),
            None => who.map(|p| p.name).or(a.process_name).unwrap_or_default(),
        };
        println!("{pid:>6}  {:<28}  {label}", a.type_name);
    }
    Ok(())
}
