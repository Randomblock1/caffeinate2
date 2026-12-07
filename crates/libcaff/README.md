# libcaff

macOS power assertions for Rust: keep the Mac awake, and see what else is keeping it awake.

- **Keep the Mac awake** with IOKit power assertions of every type Apple's `caffeinate` uses
  (`-i`, `-d`, `-s`, `-u`, `-m`), with a name, details, a human-readable reason, a timeout and
  an on-behalf-of pid.
- **See who keeps it awake:** every assertion on the system with its attribution fields,
  process and app-bundle facts, the real `SleepDisabled` value (what `pmset disablesleep`
  sets) and the lid state, read together through `RootDomain`.

No threads, no global state, no logging: every call is a synchronous request to `powerd` (or a
read of the IORegistry, the process table or an app bundle) on the calling thread. All types are
`Send + Sync`, and the crate may be used in a freshly forked child (see [Fork](#fork)). It is
the library behind [caffeinate2](https://crates.io/crates/caffeinate2).

```rust,no_run
use libcaff::{Builder, Kind};

fn main() -> Result<(), libcaff::Error> {
    let _awake = Builder::new("Rendering project.mov")
        .details("pass 2 of 7")
        .timeout(2.0 * 60.0 * 60.0) // powerd drops it after 2 h even if this process hangs
        .acquire(Kind::IdleSystemSleep)?;
    // ... the Mac will not idle-sleep until `_awake` is dropped
    Ok(())
}
```

```rust,no_run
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
```

The repository's [`examples/`][examples] has these as [`render.rs`][render] and [`who.rs`][who],
plus [`make.rs`][make]: several kinds, all or nothing, around a child process.

[examples]: https://github.com/randomblock1/caffeinate2/tree/master/crates/libcaff/examples
[render]: https://github.com/randomblock1/caffeinate2/blob/master/crates/libcaff/examples/render.rs
[who]: https://github.com/randomblock1/caffeinate2/blob/master/crates/libcaff/examples/who.rs
[make]: https://github.com/randomblock1/caffeinate2/blob/master/crates/libcaff/examples/make.rs

## Types

| Type | What it is |
|---|---|
| `Kind` | The five assertion types, each with its IOKit type string (`iokit_type`, `from_iokit_type`). |
| `Builder`, `Assertion`, `Holds` | Creating assertions: one kind (`acquire`) or several, all or nothing (`acquire_all`). |
| `snapshot()`, `AssertionInfo` | Every assertion on the system, sorted by pid and id. |
| `ProcessInfo`, `AppBundle` | Process facts by pid (`ProcessInfo::of`) and the outermost `.app` an executable is in. |
| `RootDomain`, `sleep_disabled()` | `SleepDisabled` and the lid state, read from one snapshot of the `IOPMrootDomain` property table. |
| `Error`, `ErrorKind`, `IoReturn` | A failed call: the IOKit function, a classification, and the `IOReturn` code as its own type (`kIOReturnBadArgument (0xe00002c2)`). |

`ProcessInfo::new`, `AppBundle::new`, `AssertionInfo::new` and `RootDomain::new` build values
without touching the system, for tests of code that takes them.

## Releasing

`Assertion` and `Holds` release on drop, at the cost of one IPC each; dropping never panics.
Assertions also die with the process that created them.

powerd destroys a timed assertion when its timeout fires and may give the same id to a later
assertion of the same process. So from a second before its timeout on, a release first asks
`IOPMAssertionCopyProperties` whether the id still names the assertion this guard created (same
pid, same creation time) and otherwise releases nothing: a guard kept past its timeout never
releases another assertion. Timeouts are measured on the clock that counts sleep. NaN and
infinite timeouts are refused before any IOKit call.

## Fork

Nothing in this crate starts a thread, timer, run loop or dispatch queue, installs a signal
handler, or keeps static or lazily initialised state, and no Mach port, IOKit handle or
CoreFoundation object is cached between calls. A child forked from a single-threaded parent
that has made no CoreFoundation or IOKit call may therefore call `Builder::acquire` as its first
IOKit work. (A child forked from a multi-threaded process may not use CoreFoundation at all;
that is the caller's side of the contract.)

## Private strings

The crate links no private symbol: every function it calls is public and bound by
objc2-io-kit, objc2-core-foundation or libc. It does use these private dictionary strings:

| Item | Private string | Apple behaviour | If Apple changes it |
|---|---|---|---|
| `Kind::UserActive` | type `UserIsActive` | Display-on user activity | Create fails with an `Error` |
| `Builder::on_behalf_of`, `Assertion::set_on_behalf_of` | key `AssertionOnBehalfOfPID` | Shown by pmset as the causing process; powerd suspends the assertion while that pid is suspended. Unauthenticated | Attribution falls back |
| `AssertionInfo::on_behalf_of_pid`, `AssertionInfo::type_name` | keys `AssertionOnBehalfOfPID`, `AssertionTrueType` | — | Field becomes `None`, or falls back to `AssertType` |
| `sleep_disabled`, `RootDomain::sleep_disabled` | key `SleepDisabled` on `IOPMrootDomain`, read with the public `IORegistryEntryCreateCFProperties` | Stored only as a boolean, once written | A wrong type is an `Err` |
| `RootDomain::clamshell_closed`, `RootDomain::clamshell_causes_sleep` | keys `AppleClamshellState`, `AppleClamshellCausesSleep` on `IOPMrootDomain` | Booleans; absent on Macs without a lid | The value becomes `None` |

## Not in the library

- **Writing `SleepDisabled`.** It needs root and a private call; `sleep_disabled()` only reads
  it. caffeinate2's root helper is the writer.
- **Power source, battery and thermal state**, the aggregate assertion status and remaining
  timeouts. Aggregates can be derived from `snapshot()`.
- **Change notifications.** Poll `snapshot()`.
- **Attribution policy:** which process to name for an assertion, and which programs count as
  system programs. The library supplies the facts.
- Timeout actions other than release, editing an assertion's details after creation, and the
  lid-close assertion options, which need Apple-internal entitlements.
- Other platforms, async, threads, logging and serde. For cross-platform keep-awake, see the
  `keepawake` crate.

## Platform

macOS only; on other targets the crate fails to compile with a message, so declare it under
`[target.'cfg(target_os = "macos")'.dependencies]`. Tested on Apple silicon with macOS 15, 26
and 27. The minimum Rust version is the crate's `rust-version`.

## Tests

`cargo test` never creates an assertion. The repository also has live tests, which create
short-lived assertions of the test process (at most 10 s) and run with
`cargo test -p libcaff -- --ignored --test-threads=1`; read caffeinate2's
[Development](https://github.com/randomblock1/caffeinate2#development) notes before
running them.

## License

[MIT](https://github.com/randomblock1/caffeinate2/blob/master/LICENSE.txt).
