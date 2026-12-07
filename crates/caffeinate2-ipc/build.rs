//! Derives `CAFFEINATE2_BUILD_ID`, the helper's build identity that the greeting carries and the
//! clients compare with their own copy of it, instead of hashing the helper binary.
//!
//! The id is `<version>+<32 hex digits>`: the package version and a 128-bit FNV-1a hash of every
//! file under the source trees that make up the helper and its protocol (this crate's `src`, and
//! in a workspace checkout also the helper's, `caffeinate2-sys`'s and `libcaff`'s), path and
//! bytes, in sorted path order. So it is deterministic per source tree: the same checkout gives
//! the same id in every build profile and on every machine, and any source change gives a new
//! one. Built from crates.io, only this crate's own sources are present; releases bump the
//! version there anyway. A packager can pin it with `CAFFEINATE2_BUILD_ID` in the environment.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

fn main() {
    println!("cargo:rerun-if-env-changed=CAFFEINATE2_BUILD_ID");
    let version = env::var("CARGO_PKG_VERSION").unwrap_or_default();
    if let Ok(id) = env::var("CAFFEINATE2_BUILD_ID")
        && !id.is_empty()
    {
        println!("cargo:rustc-env=CAFFEINATE2_BUILD_ID={id}");
        return;
    }
    let manifest = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap_or_default());
    let crates = manifest.parent().map(Path::to_path_buf).unwrap_or_default();
    let mut roots = vec![("caffeinate2-ipc".to_owned(), manifest.join("src"))];
    for name in ["caffeinate2-helper", "caffeinate2-sys", "libcaff"] {
        let src = crates.join(name).join("src");
        if src.is_dir() {
            roots.push((name.to_owned(), src));
        }
    }
    let mut files = Vec::new();
    for (name, root) in &roots {
        println!("cargo:rerun-if-changed={}", root.display());
        walk(root, &mut |path| {
            let rel = path.strip_prefix(root).unwrap_or(path);
            files.push((format!("{name}/{}", rel.display()), path.to_path_buf()));
        });
    }
    files.sort();
    let mut hash = Fnv128::new();
    hash.write(version.as_bytes());
    for (rel, path) in &files {
        hash.write(&[0]);
        hash.write(rel.as_bytes());
        hash.write(&[0]);
        hash.write(&fs::read(path).unwrap_or_default());
    }
    println!(
        "cargo:rustc-env=CAFFEINATE2_BUILD_ID={version}+{:032x}",
        hash.finish()
    );
}

/// Calls `each` with every regular file under `dir`, recursively.
fn walk(dir: &Path, each: &mut dyn FnMut(&Path)) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        match entry.file_type() {
            Ok(t) if t.is_dir() => walk(&path, each),
            Ok(t) if t.is_file() => each(&path),
            _ => {}
        }
    }
}

/// FNV-1a, 128-bit: an identity hash, not a security one; the binary itself is what install
/// verifies.
struct Fnv128(u128);

impl Fnv128 {
    const fn new() -> Fnv128 {
        Fnv128(0x6c62_272e_07bb_0142_62b8_2175_6295_c58d)
    }

    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 =
                (self.0 ^ u128::from(b)).wrapping_mul(0x0000_0000_0100_0000_0000_0000_0000_013b);
        }
    }

    const fn finish(&self) -> u128 {
        self.0
    }
}
