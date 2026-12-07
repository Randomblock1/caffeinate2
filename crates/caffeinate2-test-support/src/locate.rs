//! Finds another test target's executable, such as the caffeinate2 package's `probe` (its
//! `tests/probe/main.rs`). Cargo exports `CARGO_BIN_EXE_<name>` for bins only.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

/// The newest executable regular file named `<name>-` followed by 16 hex digits, built for the
/// running test's package. Cargo puts it beside the running test (`target/<profile>/deps/`) or,
/// with the per-unit build directory layout, in a sibling unit directory
/// (`build/<package>/<hash>/out/`). Plain `cargo test` builds every test target before it runs
/// any, so it is there unless the run was filtered to other targets.
///
/// # Panics
///
/// If there is none: "build it first: `cargo test --no-run --test <name>`".
#[must_use]
pub fn test_exe(name: &str) -> PathBuf {
    let exe = std::env::current_exe().expect("the test binary's path");
    let dir = exe.parent().expect("the test binary's directory");
    let mut dirs = vec![dir.to_path_buf()];
    // `build/<package>/<hash>/out/<test>-<hash>`: every unit directory of the package.
    if dir.file_name().is_some_and(|n| n == "out")
        && let Some(units) = dir.parent().and_then(Path::parent)
        && let Ok(entries) = std::fs::read_dir(units)
    {
        dirs.extend(entries.filter_map(Result::ok).map(|e| e.path().join("out")));
    }
    let prefix = format!("{name}-");
    dirs.iter()
        .filter_map(|d| std::fs::read_dir(d).ok())
        .flatten()
        .filter_map(Result::ok)
        .filter(|entry| {
            let file = entry.file_name();
            let file = file.to_string_lossy();
            file.strip_prefix(&prefix)
                .is_some_and(|hash| hash.len() == 16 && hash.bytes().all(|b| b.is_ascii_hexdigit()))
        })
        .filter_map(|entry| {
            let meta = entry.metadata().ok()?;
            let executable = meta.is_file() && meta.permissions().mode() & 0o111 != 0;
            executable.then(|| (meta.modified().ok(), entry.path()))
        })
        .max()
        .map_or_else(
            || panic!("build it first: cargo test --no-run --test {name}"),
            |(_, path)| path,
        )
}
