//! What the tests ask the operating system.
#![allow(dead_code, unused_imports)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

use std::path::{Path, PathBuf};

#[cfg(target_os = "linux")]
#[path = "linux.rs"]
mod os;
#[cfg(target_os = "macos")]
#[path = "macos.rs"]
mod os;

pub use os::*;

/// The program of examples/stand_in.rs. `cargo test` builds it.
pub fn stand_in() -> PathBuf {
    let p = Path::new(env!("CARGO_BIN_EXE_buildq")).with_file_name("examples").join("stand_in");
    assert!(p.exists(), "build it first: cargo build --example stand_in");
    p
}
