//! Records the rgb-lib commit this crate is built with, read from its own
//! `Cargo.lock`, as `RGB_LIB_REVISION`. The run reports name it, so they
//! always state the revision actually compiled rather than a hand-kept copy.

use std::{env, fs, path::Path};

fn main() {
    let lock = Path::new(&env::var("CARGO_MANIFEST_DIR").expect("set by cargo")).join("Cargo.lock");
    println!("cargo:rerun-if-changed={}", lock.display());
    let text =
        fs::read_to_string(&lock).unwrap_or_else(|e| panic!("cannot read {}: {e}", lock.display()));
    let revision = rgb_lib_revision(&text).unwrap_or_else(|| {
        panic!(
            "{} has no rgb-lib package pinned to a git commit",
            lock.display()
        )
    });
    println!("cargo:rustc-env=RGB_LIB_REVISION={revision}");
}

/// The full commit of the `rgb-lib` package: the part of its git `source`
/// after `#`, which cargo always resolves to the 40-hex commit it fetched.
fn rgb_lib_revision(lock: &str) -> Option<&str> {
    let package = lock.split("[[package]]").find(|package| {
        package
            .lines()
            .any(|line| line.trim() == r#"name = "rgb-lib""#)
    })?;
    let source = package
        .lines()
        .find_map(|line| line.trim().strip_prefix("source = \"git+"))?;
    let (_, commit) = source.strip_suffix('"')?.rsplit_once('#')?;
    (commit.len() == 40 && commit.bytes().all(|b| b.is_ascii_hexdigit())).then_some(commit)
}
