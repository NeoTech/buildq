//! What the tests ask the operating system.
#![allow(dead_code, unused_imports)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output};
use std::time::{Duration, Instant};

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

/// Longer than each of our programs needs, also on a slow machine.
const LATE: Duration = Duration::from_secs(120);

fn too_late(what: &str) -> ! {
    let all = Command::new("ps").args(["-axo", "pid,ppid,pgid,stat,command"]).output().unwrap();
    let ours = String::from_utf8_lossy(&all.stdout).into_owned();
    let ours: Vec<&str> = ours.lines().filter(|l| l.contains("target/")).collect();
    panic!("{what} does not end. Processes:\n{}", ours.join("\n"));
}

/// Wait for the end, but not for ever: a test that hangs tells nothing.
pub fn end_of(c: &mut Child) -> ExitStatus {
    let begin = Instant::now();
    loop {
        if let Some(s) = c.try_wait().unwrap() {
            return s;
        }
        if begin.elapsed() > LATE {
            too_late(&format!("process {}", c.id()));
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The same for a process whose output we read.
pub fn output_of(c: Child) -> Output {
    let (pid, (tell, hear)) = (c.id(), std::sync::mpsc::channel());
    std::thread::spawn(move || tell.send(c.wait_with_output()));
    match hear.recv_timeout(LATE) {
        Ok(out) => out.unwrap(),
        Err(_) => too_late(&format!("process {pid} or something that has its output")),
    }
}
