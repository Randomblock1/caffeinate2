//! Example: hold an idle-sleep assertion while doing work, with a 2 h timeout so powerd
//! drops it even if this process hangs. Compiled in CI, never run by `cargo test`.

use libcaff::{Builder, Kind};

fn main() -> Result<(), libcaff::Error> {
    let _awake = Builder::new("Rendering project.mov")
        .details("pass 2 of 7")
        .timeout(2.0 * 60.0 * 60.0)
        .acquire(Kind::IdleSystemSleep)?;
    render(); // the Mac will not idle-sleep in here
    Ok(()) // `_awake` dropped: released
}

fn render() {
    std::thread::sleep(std::time::Duration::from_secs(5));
}
