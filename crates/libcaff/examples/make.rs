//! Example: several kinds, all or nothing, for the life of a child process.
//! Compiled in CI, never run by `cargo test`.

use libcaff::{Builder, Kind, sleep_disabled};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let holds = Builder::new("nightly build")
        .details("make -j10")
        .acquire_all(&[Kind::IdleSystemSleep, Kind::DiskIdle])?;
    eprintln!(
        "holding {}; SleepDisabled={}",
        holds.len(),
        sleep_disabled()?
    );
    let status = std::process::Command::new("make").arg("-j10").status()?;
    holds.release()?;
    println!("make: {status}");
    Ok(())
}
