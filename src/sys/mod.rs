//! Everything that depends on the operating system. All `unsafe` code of the
//! program is below this folder, and so is each `cfg` for a system.
//!
//! The other files see only the names that are exported here. None of them has a
//! descriptor, a signal or the path of a pipe in it, so that a system without
//! these things can offer the same names.
//!
//! - `unix.rs`: what Linux and macOS have in common.
//! - `linux.rs`, `macos.rs`: the rest, with the same names in both.

#[cfg(target_os = "linux")]
#[path = "linux.rs"]
mod os;
#[cfg(target_os = "macos")]
#[path = "macos.rs"]
mod os;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod unix;

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
compile_error!("buildq works on Linux and macOS only");

pub use os::*;
pub use unix::*;

/// How a build ended.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Exit(How);

#[derive(Clone, Copy, Debug, PartialEq)]
enum How {
    Code(i32),
    Signal(i32),
}

impl Exit {
    pub fn with(code: i32) -> Exit {
        Exit(How::Code(code))
    }

    /// As a shell shows it: 128 and the number of the signal, if one ended it.
    pub fn code(self) -> i32 {
        match self.0 {
            How::Code(c) => c,
            How::Signal(s) => 128 + s,
        }
    }
}

/// A process, for the count of compilers and linkers.
pub struct Process {
    pub pid: i32,
    pub ppid: i32,
    pub name: String,
}

/// The limits for one build. Bytes; None means no limit.
#[derive(Clone, Copy)]
#[cfg_attr(target_os = "macos", allow(dead_code))]
pub struct Bounds {
    pub cpu_weight: u32,
    pub memory_high: Option<u64>,
    pub memory_max: Option<u64>,
    pub swap_max: Option<u64>,
}

/// What became of the start of a command.
pub enum Started {
    Running,
    Failed(std::io::Error),
}
